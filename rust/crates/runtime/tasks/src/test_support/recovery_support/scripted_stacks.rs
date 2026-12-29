use super::{BACKEND_ID, BACKEND_TYPE, Scripts, Stack};

/// A stack whose one backend option serves `scripts` in launch order, with the operator's access key on disk.
pub async fn stack_serving(scripts: &Scripts) -> anyhow::Result<Stack> {
  let stack =
    Stack::start_with(vec![scripts.option(BACKEND_ID, BACKEND_TYPE)], vec![BACKEND_ID.to_string()])
      .await?;
  stack.write_access_key()?;
  Ok(stack)
}

/// A stack whose backend options are `ids`, each serving `scripts` in launch order, with the operator's access key on
/// disk and a pool named `pool` whose members are `pool`.
pub async fn stack_with_pool(
  scripts: &Scripts,
  ids: &[&str],
  pool: &[&str],
) -> anyhow::Result<Stack> {
  let options = ids.iter().map(|id| scripts.option(id, BACKEND_TYPE)).collect();
  let stack = Stack::start_with(options, pool.iter().map(|id| id.to_string()).collect()).await?;
  stack.write_access_key()?;
  Ok(stack)
}
