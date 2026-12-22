//! The task object of a v2 `session create`: the `--task-file` JSON with `--approver` set in it. The server reads the
//! approver only inside this object, so a create names it in no other place.

use charliebot_cli_common::exit::CliExit;
use charliebot_store::metadata::APPROVER_FIELD;
use serde_json::{Map, Value, json};

/// The task object a create sends. Without `--approver` the task file passes through unchanged, and no task file with
/// no approver sends no task object. With an approver and no task file, the object holds the approver alone.
pub fn create_task_object(
  task_file: Option<Value>,
  approver: Option<&str>,
) -> Result<Option<Value>, CliExit> {
  let Some(approver) = approver else {
    return Ok(task_file);
  };
  let mut task = match task_file {
    None => Map::new(),
    Some(Value::Object(task)) => task,
    Some(_) => {
      return Err(CliExit::usage("--task-file must hold a JSON object to carry --approver"));
    }
  };
  if task.contains_key(APPROVER_FIELD) {
    return Err(CliExit::usage("--approver and --task-file both name the approver: name it once"));
  }
  task.insert(APPROVER_FIELD.to_string(), json!(approver));
  Ok(Some(Value::Object(task)))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn each_approver_value_sits_in_the_task_object() {
    for approver in ["parent", "user"] {
      let task = create_task_object(Some(json!({"goal": "deliver the page"})), Some(approver));
      assert_eq!(
        task.expect("the object builds"),
        Some(json!({"goal": "deliver the page", "approver": approver}))
      );
    }
  }

  #[test]
  fn an_approver_without_a_task_file_is_the_whole_task_object() {
    let task = create_task_object(None, Some("parent"));
    assert_eq!(task.expect("the object builds"), Some(json!({"approver": "parent"})));
  }

  #[test]
  fn no_approver_leaves_the_task_file_unchanged() {
    assert_eq!(create_task_object(None, None).expect("no object"), None);
    let task = json!({"goal": "deliver the page"});
    assert_eq!(
      create_task_object(Some(task.clone()), None).expect("the task file passes"),
      Some(task)
    );
  }
}
