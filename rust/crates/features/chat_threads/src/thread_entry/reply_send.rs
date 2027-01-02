//! The send of one reply under its session lock: the checks, the place a reply opens with a new top-level message (the
//! operator's direct message, or a new message in a group's main chat), the gate of an existing thread, the posts and
//! the stored reply event. `post_reply_to_thread` and `post_new_message` enter here.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::http::StatusCode;
use charliebot_compat::file_urls::ScanContext;
use charliebot_core::event_types;
use charliebot_core::paths;
use charliebot_core::reply::{OVER_BUDGET_FIELD, REPLY_BUDGET_CHARS, is_over_budget};
use charliebot_core::str_methods;
use charliebot_session_api::Handles;
use charliebot_store::message_utils::SESSION_NOT_FOUND_DETAIL;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::reply_order;
use charliebot_tasks::cold_read_advice;
use serde_json::{Value, json};

use super::delivery::{self, Outgoing};
use super::step_times::StepTimes;
use super::thread_reply::{chat_target_key, recorded_findings_for, target_key};
use crate::listener::operator_dm::{self, StartedPlace};
use crate::listener::reply::{self, ReplyTarget};
use crate::listener::reply_language;
use crate::reply_event::{MESSAGE_ID, operator_only_note, stored_receipt};
use crate::session_line::LinkForm;
use crate::session_lock::session_lock_for;
use crate::thread_base::{ThreadAdapter, ThreadPlatform, ThreadReplyError, load_chat_events};
use crate::thread_entry::file_links::{self, application_route_links, assert_no_file_server_links};
use crate::thread_entry::reply_parts::{
  ack_clear, chunk_posted, chunk_text, event_by_id, newest_thread_input, summon_of,
};
use crate::thread_entry::{pictures, repeat_key, session_root};
use crate::thread_event::REPLY_THREAD;

/// One reply request: the session that posts, its text, and the caller's context. `request_id` makes a retry of the same
/// send replay the first one; `agent_session` is the calling agent's own session, None for another caller;
/// `keep_language` is the caller's reason for posting the text past the reply-language check.
#[derive(Clone, Copy)]
pub struct Request<'a> {
  pub session_id: &'a str,
  pub text: &'a str,
  pub request_id: Option<&'a str>,
  pub run_started_at: Option<&'a str>,
  pub agent_session: Option<&'a str>,
  pub keep_language: Option<&'a str>,
}

/// Where a reply goes: the thread that the caller's `--thread` and the session's places choose, or a new message in the
/// main chat of the group `chat`, whose thread the reply registers as a place of the session.
#[derive(Clone, Copy)]
pub(super) enum Destination<'a> {
  Thread(Option<&'a str>),
  Chat(&'a str),
}

/// Take the session lock and send the reply. Every failure after this call started a place names the message that
/// opened it.
pub(super) async fn post(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  request: Request<'_>,
  destination: Destination<'_>,
  pictures: &[PathBuf],
) -> Result<Value, ThreadReplyError> {
  let entered = Instant::now();
  let _session_guard = session_lock_for(request.session_id).lock_owned().await;
  let lock_ms = entered.elapsed().as_millis();
  let mut started = None;
  send(adapter, handles, request, destination, pictures, &mut started, lock_ms).await.map_err(
    |error| match &started {
      Some(place) => place.name_in(adapter.platform(), error),
      None => error,
    },
  )
}

/// The body of `post`, under its session lock. `started` receives the place this call started.
async fn send(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  request: Request<'_>,
  destination: Destination<'_>,
  pictures: &[PathBuf],
  started: &mut Option<StartedPlace>,
  lock_ms: u128,
) -> Result<Value, ThreadReplyError> {
  let Request { session_id, text, request_id, run_started_at, agent_session, keep_language } =
    request;
  let locked = Instant::now();
  let mut steps = StepTimes::start();
  let features = &handles.features;
  let findings = features.unglossed_findings(&[text]).map_err(ThreadReplyError::failure)?;
  if let Some(reason) = cold_read_advice::refusal_of(&findings) {
    return Err(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, reason));
  }
  let platform = adapter.platform();
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  // A new group message leaves the session's places as they are: it starts a place of its own.
  let (chat, mut reply_target) = match destination {
    Destination::Thread(thread) => {
      (None, reply::reply_target(features, platform, session_id, thread).await?)
    }
    Destination::Chat(chat) => {
      features.store.get_session(session_id).await?.ok_or_else(|| {
        ThreadReplyError::refused(StatusCode::NOT_FOUND, SESSION_NOT_FOUND_DETAIL)
      })?;
      (Some(chat), ReplyTarget { origin: Value::Null, listener: None })
    }
  };
  if str_methods::strip(text).is_empty() {
    return Err(ThreadReplyError::refused(StatusCode::UNPROCESSABLE_ENTITY, "Reply text is empty"));
  }
  if keep_language.is_some_and(|reason| str_methods::strip(reason).is_empty()) {
    return Err(ThreadReplyError::refused(
      StatusCode::UNPROCESSABLE_ENTITY,
      "Keep-language reason is empty",
    ));
  }
  let post_request_id = request_id.map(str::to_string).unwrap_or_else(|| {
    format!("operator-reply:{}", charliebot_store::control_events::new_request_id())
  });
  let created_after =
    run_started_at.map(str::to_string).unwrap_or_else(|| UtcDateTime::now().to_isoformat_text());
  let operator_only_links = application_route_links(text, config.server.port);
  let scan_context = ScanContext {
    server_port: config.server.port,
    charliebot_home: config.charliebot_home.clone(),
    session_dir: features.store.session_dir(session_id),
    user_home: PathBuf::from(paths::expanduser("~")),
  };
  // A session with no place opens the operator's direct-message place, and a reply that names a group opens a new
  // message in its main chat; the first body is the new thread's root. The link check and the picture uploads run
  // first, so a refused reply leaves nothing behind. The bodies post the platform's link form of the text; the checks
  // and the stored event keep the session's own.
  let opens = reply_target.origin.is_null();
  let split = match platform.link_form {
    LinkForm::Slack => chunk_posted,
    LinkForm::Plain => chunk_text,
  };
  // A group message holds the session's own text alone: the session line and the page stamp stay in direct messages.
  let (root_text, root_bodies) = match chat {
    Some(_) => (text.to_string(), split(text, platform.max_post_chars)),
    None => {
      let stamped = file_links::stamp_pages(text, config.server.public_url.as_deref(), session_id);
      let bodies =
        session_root::bodies(features, platform, &config, session_id, &stamped, split).await?;
      (stamped, bodies)
    }
  };
  steps.mark("target");
  let address = match chat {
    Some(chat) => adapter.group_address(chat)?,
    None if opens => Value::Null,
    None => adapter.address_of(&reply_target.origin),
  };
  assert_no_file_server_links(adapter.as_ref(), &address, text, Some(&scan_context)).await?;
  file_links::assert_linked_pages_read(features, session_id, text, &scan_context).await?;
  // The repeat key of a new group message names its group, so one run's same text to two groups posts in each.
  let first_key = match chat {
    Some(chat) => format!("{}#1", repeat_key::in_thread(&post_request_id, chat)),
    None => format!("{post_request_id}#1"),
  };
  let mut early_picture_ids = None;
  if opens {
    early_picture_ids = Some(pictures::upload(adapter, pictures).await?);
    if let Some(request_id) = request_id
      && let Some(existing) = match chat {
        Some(chat) => {
          repeat_key::stored_reply(features, platform, session_id, request_id, chat, text)?
        }
        None => {
          repeat_key::stored_reply_in_any_thread(features, platform, session_id, request_id, text)?
        }
      }
    {
      return Ok(stored_receipt(&existing, &operator_only_links, platform, chat.is_some()));
    }
    if agent_session.is_some_and(|agent| agent != session_id) {
      return Err(ThreadReplyError::refused(
        StatusCode::FORBIDDEN,
        "an agent may open a new conversation only for its own session",
      ));
    }
    let (target, place) =
      operator_dm::start_place(adapter, handles, session_id, chat, &root_bodies[0], &first_key)
        .await?;
    reply_target = target;
    *started = Some(place);
  }
  let address = adapter.address_of(&reply_target.origin);
  steps.mark("links");

  let chat_events = load_chat_events(features, session_id).await?;
  steps.mark("load_log");
  // The running turn's receipts name the inputs it received. The newest one carrying this platform's block binds the
  // reply's ack, and a receipt of a nudge resolves to the summon the nudge was posted for.
  let receipt_ids: Vec<String> =
    reply_order::running_receipts(&features.store, session_id, &chat_events)?
      .into_iter()
      .map(|receipt| receipt.input_event_id)
      .collect();
  steps.mark("receipts");
  // A reply answers only the summons of its own thread.
  let posted_thread = thread_id_of_origin(platform, &reply_target.origin)?;
  let own_receipts: Vec<String> = receipt_ids
    .into_iter()
    .filter(|id| {
      event_by_id(chat_events.as_slice(), id)
        .and_then(|event| event.get(platform.name).cloned())
        .is_none_or(|block| {
          (platform.listener.thread_of)(&block).is_none_or(|thread| thread == posted_thread)
        })
    })
    .collect();
  let bound = newest_thread_input(platform, &chat_events, &own_receipts);
  let summon = bound.as_ref().map(|(id, block)| summon_of(block, id));
  let ack_block = bound.as_ref().map(|(_, block)| (*block).clone());
  // A new group message keeps its repeat key on its group; its stored payload still names the thread it started.
  let repeat_thread = chat.unwrap_or(&posted_thread);
  let event_id =
    request_id.map(|request_id| repeat_key::event_id(session_id, request_id, repeat_thread));
  if let Some(request_id) = request_id
    && let Some(existing) =
      repeat_key::stored_reply(features, platform, session_id, request_id, repeat_thread, text)?
  {
    return Ok(stored_receipt(&existing, &operator_only_links, platform, chat.is_some()));
  }
  steps.mark("stored_reply");
  // A direct message this call just opened has had no read: it holds no message from another person. A group
  // message's cold read is keyed by its group.
  let thread_reply_findings = match chat {
    Some(chat) => {
      recorded_findings_for(features, session_id, text, &chat_target_key(platform, chat))?
    }
    None if opens => Vec::new(),
    None => {
      let target = target_key(platform, &reply_target.origin)?;
      recorded_findings_for(features, session_id, text, &target)?
    }
  };
  steps.mark("findings");

  // A place this call just opened holds only its own root: there is nothing to have read first, and an answer that
  // already arrived is the session's next turn.
  let thread_messages = if opens {
    Vec::new()
  } else {
    reply::judge_reply(
      adapter,
      handles,
      session_id,
      &reply_target,
      summon.as_deref(),
      &config,
      &mut steps,
    )
    .await?
  };
  steps.mark("judge");
  // A post that opens a new conversation has no thread language to follow, and `--keep-language` posts as written.
  if !opens && keep_language.is_none() {
    reply_language::hold(
      adapter,
      handles,
      session_id,
      &reply_target,
      summon.as_deref(),
      &thread_messages,
      text,
    )
    .await?;
  }
  let root_posted = opens
    || session_root::retries_opening(
      adapter.as_ref(),
      &address,
      &chat_events,
      &thread_messages,
      &posted_thread,
      request_id,
      &root_bodies[0],
    )
    .await?;
  let bodies = if root_posted {
    root_bodies
  } else if root_text != text && adapter.is_operator_dm(&address).await? {
    split(&root_text, platform.max_post_chars)
  } else {
    split(text, platform.max_post_chars)
  };
  // Where the platform itself drops a repeated key, across threads too, the key names the thread.
  let key_base = if platform.recheck_after_failed_post {
    post_request_id.clone()
  } else {
    repeat_key::in_thread(&post_request_id, &posted_thread)
  };
  let mut post_keys: Vec<String> =
    (1..=bodies.len()).map(|number| format!("{key_base}#{number}")).collect();
  // The root of a new place posts before its thread exists, so its key holds no thread.
  if root_posted {
    post_keys[0] = first_key;
  }
  let picture_ids = match early_picture_ids {
    Some(ids) => ids,
    None => pictures::upload(adapter, pictures).await?,
  };
  let outgoing = Outgoing {
    address: &address,
    session_id,
    bodies: &bodies,
    post_keys: &post_keys,
    root_posted,
    created_after: &created_after,
    thread_messages: &thread_messages,
    picture_ids: &picture_ids,
  };
  steps.mark("bodies_pictures");
  let checks_ms = locked.elapsed().as_millis();
  let posting = Instant::now();
  let picture_links = delivery::deliver(adapter, handles, started, &outgoing).await?;
  let post_ms = posting.elapsed().as_millis();

  let chars = text.chars().count();
  drop(bound);
  // The store appends to its cached event list in place. Release the Arc before the same write.
  drop(chat_events);
  let mut payload = json!({"chars": chars, "chunks": bodies.len(), (REPLY_THREAD): posted_thread});
  if let Some(reason) = keep_language {
    payload["keep_language"] = json!(reason);
  }
  if !thread_reply_findings.is_empty() {
    payload["findings"] = json!(thread_reply_findings);
  }
  let _event = if let (Some(request_id), Some(event_id)) = (request_id, event_id.as_deref()) {
    let event = json!({
      "id": event_id,
      (event_types::REQUEST_ID): request_id,
      "type": platform.reply_event_type,
      "content": text,
      (platform.reply_event_type): payload,
    });
    let epoch = features.store.prime_aggregator(session_id).await?;
    let event = {
      let (guard, stored) = features
        .store
        .lock_with_stored_event(session_id, Some(event_id), || async {
          features.store.control_lock_with_facts(&[session_id]).await
        })
        .await?;
      if let Some(existing) = charliebot_store::control_events::replay_request_event(
        stored.iter(),
        event_id,
        request_id,
        platform.reply_event_type,
        text,
        None,
      )? {
        guard.release().await?;
        return Ok(stored_receipt(&existing, &operator_only_links, platform, chat.is_some()));
      }
      let event = features.store.append_chat_event_locked(&guard, session_id, event)?;
      guard.release().await?;
      event
    };
    features.store.announce_appended_event(session_id, &event, epoch).await?;
    event
  } else {
    features
      .store
      .persist_and_broadcast(
        session_id,
        json!({
          "type": platform.reply_event_type,
          "content": text,
          (platform.reply_event_type): payload,
        }),
      )
      .await?
  };
  if let Some(block) = &ack_block {
    ack_clear(adapter, block, session_id);
  }
  let over_budget = is_over_budget(chars);
  let event = format!("{}_reply_posted", platform.name);
  let thread = adapter.log_fields(&address);
  tracing::info!(
    %event,
    session = session_id,
    thread = %thread,
    chars,
    chunks = bodies.len(),
    over_budget,
    budget = REPLY_BUDGET_CHARS,
    lock_ms,
    checks_ms,
    post_ms,
    steps_ms = steps.line(),
  );
  let note = operator_only_note(&operator_only_links);
  let mut readback = json!({
    "posted": true,
    "text": text,
    "operator_only_note": note,
    "chars": chars,
    "chunks": bodies.len(),
    (OVER_BUDGET_FIELD): over_budget,
  });
  if chat.is_some() {
    readback[MESSAGE_ID] = json!(posted_thread);
  }
  pictures::add_links(&mut readback, &picture_links);
  Ok(readback)
}

/// The thread id of a reply target's origin.
fn thread_id_of_origin(
  platform: &ThreadPlatform,
  origin: &Value,
) -> Result<String, ThreadReplyError> {
  (platform.listener.thread_of)(origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} origin carries no thread id", platform.name))
  })
}
