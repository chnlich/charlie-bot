use super::*;

impl OpenCodeServer {
  pub(super) fn adopt_process(
    self: &Arc<Self>,
    record: ServerRecord,
    record_path: PathBuf,
    turns: Vec<(RunRecord, PathBuf, TurnRecord)>,
  ) -> anyhow::Result<()> {
    let client = charliebot_compat::http_client::client(&Settings::from_env())
      .context("building the OpenCode HTTP client")?;
    let (exit_tx, exit) = watch::channel(None);
    let process = Arc::new(ServerProcess {
      pid: record.pid,
      pid_start: record.pid_start.clone(),
      exit,
      base_url: Mutex::new(Some(record.base_url.clone())),
      client: Mutex::new(Some(client)),
      password: record.password.clone(),
      record_path,
      log_path: PathBuf::from(&record.log_path),
      adopted: true,
    });
    let (connected_tx, connected) = watch::channel(false);
    let (reader_done_tx, reader_done) = watch::channel(None);
    {
      let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
      state.process = Some(Arc::clone(&process));
      state.version = Some(record.version);
      state.connected = Some(connected);
      state.connected_tx = Some(connected_tx);
      state.reader_done = Some(reader_done);
      state.reader_done_tx = Some(reader_done_tx);
      state.adopted = true;
    }
    for (run, run_directory, turn) in turns {
      let process_id = run.pid.context("live adopted OpenCode run has no process id")?;
      let process_start =
        run.pid_start.context("live adopted OpenCode run has no process start time")?;
      self.register_adopted(
        &turn.session_id,
        &run_directory.display().to_string(),
        process_id,
        process_start,
      )?;
    }
    let pid = record.pid;
    let pid_start = record.pid_start;
    self.track(tokio::spawn(async move {
      loop {
        if !is_same_process(pid, &pid_start) {
          let _ = exit_tx.send(Some(Ok(0)));
          return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
      }
    }));
    Ok(())
  }

  pub(super) fn start_adopted_reader(self: &Arc<Self>) {
    let process = self.process().expect("adopted process was registered before its reader");
    self.start_event_reader(process);
    self.start_exit_watcher();
    let turns = self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .turns
      .values()
      .cloned()
      .collect::<Vec<_>>();
    for turn in turns {
      self.track(tokio::spawn(async move {
        let start = turn.origin.pinned_start().expect("an adopted server holds only adopted turns");
        while is_same_process(turn.process_id, start) {
          tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if let Err(error) = turn.finish().await {
          tracing::error!(target: AGENTS_LOG_TARGET, session_id = %turn.session_id, error = %error, "opencode_adopted_turn_end_failed");
        }
      }));
    }
    if self.state.lock().expect("opencode server state mutex is not poisoned").turns.is_empty() {
      let server = Arc::clone(self);
      self.track(tokio::spawn(async move {
        if let Err(error) = server.stop().await {
          tracing::error!(target: AGENTS_LOG_TARGET, error = %error, "opencode_orphan_server_stop_failed");
        }
      }));
    }
  }

  pub(super) fn start_event_reader(self: &Arc<Self>, process: Arc<ServerProcess>) {
    let weak = Arc::downgrade(self);
    let (connected_tx, reader_done_tx) = {
      let state = self.state.lock().expect("opencode server state mutex is not poisoned");
      (
        state.connected_tx.as_ref().expect("connected channel was registered").clone(),
        state.reader_done_tx.as_ref().expect("reader channel was registered").clone(),
      )
    };
    self.track(tokio::spawn(async move {
      let reason = read_events(Arc::clone(&process), connected_tx, weak.clone()).await;
      let _ = reader_done_tx.send(Some(reason.clone()));
      if let Some(server) = weak.upgrade() {
        server.lose(reason).await;
      }
    }));
  }

  pub(super) fn start_exit_watcher(self: &Arc<Self>) {
    let process = self.process().expect("server process was registered before its watcher");
    let weak = Arc::downgrade(self);
    self.track(tokio::spawn(async move {
      let code = wait_exit(&process).await;
      if let Some(server) = weak.upgrade() {
        let reason = match code {
          Ok(code) => format!("opencode serve exited with code {code}: {}", process.tail_text()),
          Err(error) => format!("opencode serve wait failed: {error}"),
        };
        server.lose(reason).await;
      }
    }));
  }

  /// The server start, skipped while the server is already running.
  pub async fn ensure_running(self: &Arc<Self>) -> anyhow::Result<()> {
    let _guard = self.start_lock.lock().await;
    if self.process_alive() {
      return Ok(());
    }
    if self.state.lock().expect("opencode server state mutex is not poisoned").process.is_some() {
      self.shutdown_locked(false).await?;
    }
    #[cfg(test)]
    self.observe_start_claims_test();
    if let Err(error) = self.start_locked().await {
      if let Err(cleanup_error) = self.shutdown_locked(false).await {
        tracing::error!(target: AGENTS_LOG_TARGET, error = %cleanup_error, "opencode_start_cleanup_failed");
      }
      return Err(error);
    }
    Ok(())
  }

  /// The stop of the server process. A later turn starts a new process.
  pub async fn stop(&self) -> anyhow::Result<()> {
    let _guard = self.start_lock.lock().await;
    self.shutdown_locked(false).await
  }

  /// The claim on a directory, held until this turn finishes.
  pub async fn claim(&self, directory: &str) {
    let _guard = self.release_lock.lock().await;
    let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
    *state.claims.entry(directory.to_string()).or_default() += 1;
  }

  /// The release of a directory claim, which also unloads every loaded directory no turn claims.
  pub async fn release_claim(self: &Arc<Self>, directory: &str) -> anyhow::Result<()> {
    let _guard = self.release_lock.lock().await;
    let (should_arm_idle, release_ready) = {
      let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
      let count =
        state.claims.get_mut(directory).expect("only a claimed directory can be released");
      *count -= 1;
      if *count == 0 {
        state.claims.remove(directory);
      }
      let no_claims_or_turns = state.claims.is_empty() && state.turns.is_empty();
      let process_ready = !state.stopping
        && state.process.as_ref().is_some_and(|process| process.alive())
        && state.version.is_some()
        && state.connected.as_ref().is_some_and(|connected| *connected.borrow())
        && state.reader_done.as_ref().is_some_and(|reader_done| reader_done.borrow().is_none());
      let should_arm_idle = no_claims_or_turns && process_ready;
      (should_arm_idle, process_ready)
    };
    if should_arm_idle {
      self.arm_idle();
    }
    if !release_ready {
      return Ok(());
    }
    #[cfg(test)]
    self.wait_release_claim_gate_test().await;
    let response =
      self.client_request(Method::GET, "/api/debug/location")?.send().await?.error_for_status()?;
    let locations = response.json::<Value>().await?;
    let locations = locations.as_array().context("opencode location list is not an array")?;
    for location in locations {
      let loaded = location
        .get("directory")
        .and_then(Value::as_str)
        .context("opencode location has no string directory")?;
      let claimed = self
        .state
        .lock()
        .expect("opencode server state mutex is not poisoned")
        .claims
        .contains_key(loaded);
      if claimed {
        continue;
      }
      let response = self
        .client_request(Method::DELETE, "/api/debug/location")?
        .query(&[("location[directory]", loaded)])
        .send()
        .await?;
      if !response.status().is_success() {
        bail!(
          "opencode release of directory {loaded} returned HTTP {}",
          response.status().as_u16()
        );
      }
    }
    Ok(())
  }

  pub(super) fn process(&self) -> anyhow::Result<Arc<ServerProcess>> {
    self
      .state
      .lock()
      .expect("opencode server state mutex is not poisoned")
      .process
      .clone()
      .context("opencode server is not running")
  }

  pub(super) fn timeouts(&self) -> anyhow::Result<ServerTimeouts> {
    self.pool().map(|pool| pool.timeouts)
  }

  pub(super) fn pool(&self) -> anyhow::Result<Arc<OpenCodeServerPool>> {
    self.pool.upgrade().context("opencode server pool was dropped")
  }

  pub(super) async fn start_locked(self: &Arc<Self>) -> anyhow::Result<()> {
    let pool = self.pool()?;
    let program = &pool.host.program;
    if !program.program.is_file() {
      bail!("opencode 2.0 binary not found at {}", program.display.display());
    }
    for path in [pool.host.data_dir(), pool.host.state_dir(), pool.host.cache_dir()] {
      fs::create_dir_all(&path).with_context(|| format!("creating {}", path.display()))?;
    }
    let password = Uuid::new_v4().simple().to_string();
    let mut env = self.server_env(&password)?;
    let store_dir = pool.host.store_dir();
    let log_path = store_dir.join("logs").join(format!("server-{}.log", Uuid::new_v4().simple()));
    let mut args = program.args.clone();
    args.extend(["serve".into(), "--port".into(), "0".into()]);
    let spec = SpawnSpec::new(
      program.program.as_os_str(),
      args,
      Some(store_dir),
      std::mem::take(&mut env).into_iter().map(|(key, value)| (key.into(), value.into())).collect(),
      None,
      SessionCgroupConfig::disabled(),
    );
    let SpawnedChild { mut child, .. } =
      spawn_detached_files(&spec, &log_path, &log_path, SpawnSetup::None).await?;
    let pid = child.id().context("opencode serve did not expose its process id")?;
    let pid_start = try_read_pid_stat(pid)
      .map_err(|error| anyhow::anyhow!("reading opencode serve process start time: {error}"))?
      .pid_start;
    let record_directory =
      pool.host.profile_home.join(home::OPENCODE_DIR_NAME).join(relay::SERVER_DIRECTORY_NAME);
    let record_path = record_directory.join(format!("server-{pid}-{pid_start}.json"));
    let (exit_tx, exit_rx) = watch::channel(None);
    let process = Arc::new(ServerProcess {
      pid,
      pid_start,
      exit: exit_rx,
      base_url: Mutex::new(None),
      client: Mutex::new(None),
      password,
      record_path,
      log_path: log_path.clone(),
      adopted: false,
    });
    {
      let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
      state.process = Some(Arc::clone(&process));
      state.version = None;
      state.stopping = false;
      state.pending.clear();
      state.settled.clear();
      state.tasks.clear();
      let (connected_tx, connected_rx) = watch::channel(false);
      let (reader_done_tx, reader_done_rx) = watch::channel(None);
      state.connected = Some(connected_rx);
      state.connected_tx = Some(connected_tx);
      state.reader_done = Some(reader_done_rx);
      state.reader_done_tx = Some(reader_done_tx);
    }
    tokio::spawn(async move {
      let code = match child.wait().await {
        Ok(status) => {
          Ok(proc_status::code_of(status).expect("an exit status has a code or signal"))
        }
        Err(error) => Err(error.to_string()),
      };
      if exit_tx.send(Some(code)).is_err() {
        tracing::debug!(target: AGENTS_LOG_TARGET, pid, "opencode_exit_receiver_dropped");
      }
    });
    let url = self.read_listening_url(&process).await?;
    *process.base_url.lock().expect("opencode server URL mutex is not poisoned") =
      Some(url.clone());
    let client = charliebot_compat::http_client::client(&Settings::from_env())
      .context("building the opencode HTTP client")?;
    *process.client.lock().expect("opencode HTTP client mutex is not poisoned") = Some(client);
    let info = self
      .client_request(Method::GET, "/api/info")?
      .send()
      .await?
      .error_for_status()?
      .json::<Value>()
      .await?;
    let version = info
      .get("version")
      .and_then(Value::as_str)
      .context("opencode /api/info has no string version")?;
    if version.split('.').next() != Some("2") {
      bail!(
        "{} reports opencode {version}; CharlieBot needs the 2.x server",
        program.display.display()
      );
    }
    self.state.lock().expect("opencode server state mutex is not poisoned").version =
      Some(version.to_string());
    relay::write_server_record(
      &process.record_path,
      &ServerRecord {
        pid,
        pid_start: process.pid_start.clone(),
        base_url: url.clone(),
        password: process.password.clone(),
        proxy_url: self.proxy_url.clone(),
        version: version.to_string(),
        started_at: charliebot_core::timefmt::utc_now_iso(),
        log_path: process.log_path.display().to_string(),
        exit_reason: None,
      },
    )?;
    self.start_event_reader(Arc::clone(&process));
    self.start_exit_watcher();
    self.await_connected().await?;
    self.arm_idle();
    tracing::info!(target: AGENTS_LOG_TARGET, pid, url, version, "opencode_server_started");
    Ok(())
  }

  pub(super) async fn read_listening_url(&self, process: &ServerProcess) -> anyhow::Result<String> {
    let deadline = Instant::now() + self.timeouts()?.start;
    let display_path = self.pool()?.host.program.display.display().to_string();
    let timeout_seconds = self.timeouts()?.start.as_secs_f64();
    let listen_re = LISTEN_RE.get_or_init(|| {
      Regex::new(r"server listening on (http://\S+)")
        .expect("the listening-address pattern is a valid regex")
    });
    loop {
      let bytes = tokio::time::timeout_at(deadline, tokio::fs::read(&process.log_path))
        .await
        .map_err(|_| {
          anyhow::anyhow!(
            "{display_path} serve did not print its listening address within {timeout_seconds} s"
          )
        })??;
      let text = String::from_utf8_lossy(&bytes);
      if let Some(capture) = listen_re.captures(&text) {
        return Ok(capture[1].to_string());
      }
      if !process.alive() {
        bail!(
          "{} serve exited before printing its listening address: {}",
          self.pool()?.host.program.display.display(),
          process.tail_text()
        );
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
  }

  pub(super) async fn await_connected(&self) -> anyhow::Result<()> {
    let (mut connected, mut reader_done) = {
      let state = self.state.lock().expect("opencode server state mutex is not poisoned");
      (
        state.connected.as_ref().expect("connected channel was registered").clone(),
        state.reader_done.as_ref().expect("reader channel was registered").clone(),
      )
    };
    let deadline = Instant::now() + self.timeouts()?.start;
    loop {
      if *connected.borrow() {
        return Ok(());
      }
      if let Some(reason) = reader_done.borrow().clone() {
        bail!("opencode event stream ended before server.connected: {reason}");
      }
      tokio::time::timeout_at(deadline, async {
        tokio::select! {
          result = connected.changed() => result.context("opencode connected channel closed"),
          result = reader_done.changed() => result.context("opencode event reader channel closed"),
        }
      })
      .await
      .map_err(|_| {
        anyhow::anyhow!("opencode event stream did not report server.connected in time")
      })??;
    }
  }

  pub(super) async fn lose(self: &Arc<Self>, reason: String) {
    let _guard = self.start_lock.lock().await;
    let process =
      self.state.lock().expect("opencode server state mutex is not poisoned").process.clone();
    if let Some(process) = process
      && let Err(error) = relay::write_server_exit_reason(&process.record_path, reason.clone())
    {
      tracing::error!(target: AGENTS_LOG_TARGET, path = %process.record_path.display(), error = %error, "opencode_server_exit_record_failed");
    }
    let turns = {
      let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
      if state.process.is_none() || state.stopping {
        return;
      }
      state.stopping = true;
      state.turns.values().cloned().collect::<Vec<_>>()
    };
    for turn in &turns {
      if let Err(error) = turn.finish().await {
        tracing::error!(target: AGENTS_LOG_TARGET, session_id = %turn.session_id, error = %error, "opencode_turn_end_failed");
      }
    }
    if let Err(error) = self.shutdown_locked(true).await {
      tracing::error!(target: AGENTS_LOG_TARGET, error = %error, "opencode_server_shutdown_failed");
    }
    tracing::error!(target: AGENTS_LOG_TARGET, reason, turns = turns.len(), "opencode_server_lost");
  }

  pub(super) fn arm_idle(self: &Arc<Self>) {
    let Ok(timeouts) = self.timeouts() else {
      return;
    };
    let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
    if !state.turns.is_empty()
      || !state.claims.is_empty()
      || state.stopping
      || state.process.as_ref().is_none_or(|process| !process.alive())
    {
      return;
    }
    if let Some(idle) = state.idle.take() {
      idle.abort();
    }
    let weak = Arc::downgrade(self);
    state.idle = Some(tokio::spawn(async move {
      tokio::time::sleep(timeouts.heavy_check).await;
      if let Some(server) = weak.upgrade()
        && let Err(error) = server.stop_when_idle(timeouts).await
      {
        tracing::error!(target: AGENTS_LOG_TARGET, error = %error, "opencode_server_idle_check_failed");
      }
    }));
  }

  pub(super) async fn stop_when_idle(
    self: &Arc<Self>,
    timeouts: ServerTimeouts,
  ) -> anyhow::Result<()> {
    let _guard = self.start_lock.lock().await;
    #[cfg(test)]
    self.signal_idle_release_lock_waiting_test();
    let heavy_shutdown = {
      let _release_guard = self.release_lock.lock().await;
      let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
      if state.turns.is_empty()
        && state.claims.is_empty()
        && state.process.as_ref().is_some_and(|process| process.alive())
        && !state.stopping
      {
        let pid = state.process.as_ref().expect("a live opencode server has a process").pid;
        #[cfg(test)]
        {
          state.test_heavy_check_count += 1;
        }
        #[cfg(test)]
        let rss_mb = match timeouts.heavy_rss_override {
          Some(rss_mb) => rss_mb,
          None => process_rss_mb(pid)?,
        };
        #[cfg(not(test))]
        let rss_mb = process_rss_mb(pid)?;
        if rss_mb > timeouts.heavy_rss_mb {
          state.stopping = true;
          Some((pid, rss_mb))
        } else {
          None
        }
      } else {
        None
      }
    };
    if let Some((pid, rss_mb)) = heavy_shutdown {
      tracing::info!(target: AGENTS_LOG_TARGET, pid, rss_mb = round_rss(rss_mb), "opencode_server_heavy_exit");
      #[cfg(test)]
      self.wait_heavy_shutdown_gate_test().await;
      self.shutdown_locked(false).await?;
      return Ok(());
    }
    drop(_guard);
    tokio::time::sleep(timeouts.idle_exit.saturating_sub(timeouts.heavy_check)).await;
    let _guard = self.start_lock.lock().await;
    let idle = {
      #[cfg(test)]
      self.signal_idle_release_lock_waiting_test();
      let _release_guard = self.release_lock.lock().await;
      let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
      if !state.turns.is_empty()
        || !state.claims.is_empty()
        || state.process.as_ref().is_none_or(|process| !process.alive())
        || state.stopping
      {
        return Ok(());
      }
      state.stopping = true;
      state.process.as_ref().map(|process| process.pid)
    };
    if let Some(pid) = idle {
      tracing::info!(target: AGENTS_LOG_TARGET, pid, "opencode_server_idle_exit");
    }
    if let Err(error) = self.shutdown_locked(false).await {
      tracing::error!(target: AGENTS_LOG_TARGET, error = %error, "opencode_server_idle_shutdown_failed");
    }
    Ok(())
  }

  pub(super) async fn shutdown_locked(&self, preserve_record: bool) -> anyhow::Result<()> {
    let (process, tasks, idle) = {
      let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
      state.stopping = true;
      (state.process.clone(), std::mem::take(&mut state.tasks), state.idle.take())
    };
    if let Some(process) = &process
      && process.alive()
    {
      let profile_home = &self.pool()?.host.profile_home;
      kill_owned_process_group(process.pid, profile_home, Signal::SIGTERM);
      if tokio::time::timeout(self.timeouts()?.stop, wait_exit(process)).await.is_err() {
        tracing::warn!(target: AGENTS_LOG_TARGET, pid = process.pid, "opencode_server_stop_timeout");
        kill_owned_process_group(process.pid, profile_home, Signal::SIGKILL);
        wait_exit(process).await?;
      }
    }
    let current = tokio::task::try_id();
    if let Some(idle) = idle {
      abort_and_join(idle, current).await;
    }
    for task in tasks {
      abort_and_join(task, current).await;
    }
    if let Some(process) = &process
      && !preserve_record
    {
      match fs::remove_file(&process.record_path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
          return Err(error).with_context(|| format!("removing {}", process.record_path.display()));
        }
      }
    }
    let mut state = self.state.lock().expect("opencode server state mutex is not poisoned");
    state.process = None;
    state.connected = None;
    state.connected_tx = None;
    state.reader_done = None;
    state.reader_done_tx = None;
    state.version = None;
    state.adopted = false;
    state.pending.clear();
    state.settled.clear();
    Ok(())
  }
}
