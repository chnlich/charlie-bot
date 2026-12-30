//! The Git invocations a verify run may make: the read-only inspection commands. `writing_subcommand` reads the words
//! after `git` and names the invocation when it changes the repository or writes a file. Each subcommand that is not
//! listed as read-only counts as writing, so a new or unlisted subcommand is refused rather than passed.

use charliebot_core::git::{GLOBAL_VALUE_OPTIONS, READ_ONLY_SUBCOMMANDS, VERIFY_OPTION};

/// The options of `git branch` that change a branch, each one named by its exact spelling or short letter.
const BRANCH_WRITE_OPTIONS: &[&str] = &[
  "-d",
  "-D",
  "-m",
  "-M",
  "-c",
  "-C",
  "-f",
  "-u",
  "--force",
  "--delete",
  "--move",
  "--copy",
  "--set-upstream-to",
  "--unset-upstream",
  "--edit-description",
];

/// The options that make `git branch` list branches, so a positional word names a filter and not a new branch.
const BRANCH_LIST_OPTIONS: &[&str] = &[
  "-l",
  "--list",
  "-a",
  "--all",
  "-r",
  "--remotes",
  "-v",
  "-vv",
  "--verbose",
  "--show-current",
  "--contains",
  "--no-contains",
  "--merged",
  "--no-merged",
  "--points-at",
  "--format",
  "--sort",
  "--color",
  "--no-color",
  "-i",
  "--ignore-case",
];

/// The options of `git tag` that create, change or delete a tag.
const TAG_WRITE_OPTIONS: &[&str] = &[
  "-a",
  "-s",
  "-u",
  "-f",
  "-d",
  "-m",
  "-F",
  "-e",
  "--annotate",
  "--sign",
  "--force",
  "--delete",
  "--message",
  "--file",
  "--edit",
  "--local-user",
];

/// The options that make `git tag` list tags, so a positional word names a filter and not a new tag.
const TAG_LIST_OPTIONS: &[&str] = &[
  "-l",
  "--list",
  "-n",
  "--contains",
  "--no-contains",
  "--merged",
  "--no-merged",
  "--points-at",
  "--format",
  "--sort",
  "--color",
  "--no-color",
  "-v",
  VERIFY_OPTION,
];

/// The options of `git config` that write, unset or edit a value.
const CONFIG_WRITE_OPTIONS: &[&str] = &[
  "--add",
  "--unset",
  "--unset-all",
  "--replace-all",
  "--edit",
  "-e",
  "--remove-section",
  "--rename-section",
];

/// The options of `git config` that take a separate value, so the word after them is not a key or value.
const CONFIG_VALUE_OPTIONS: &[&str] = &["-f", "--file", "--blob", "--type", "--default"];

/// The option of `git hash-object` that writes the object into the repository.
const HASH_WRITE_OPTIONS: &[&str] = &["-w"];

/// The subcommand of one git invocation when the invocation writes, `None` when it only reads. `args` are the words
/// after `git`.
pub fn writing_subcommand(args: &[String]) -> Option<String> {
  let mut index = 0;
  while let Some(arg) = args.get(index).filter(|arg| arg.starts_with('-')) {
    index += if GLOBAL_VALUE_OPTIONS.contains(&arg.as_str()) { 2 } else { 1 };
  }
  let subcommand = args.get(index)?;
  let rest = &args[index + 1..];
  if rest.iter().any(|arg| arg == "--output" || arg.starts_with("--output=")) {
    return Some(format!("{subcommand} --output"));
  }
  let writes = match subcommand.as_str() {
    name if READ_ONLY_SUBCOMMANDS.contains(&name) => false,
    "branch" => ref_writes(rest, BRANCH_WRITE_OPTIONS, BRANCH_LIST_OPTIONS),
    "tag" => ref_writes(rest, TAG_WRITE_OPTIONS, TAG_LIST_OPTIONS),
    "config" => config_writes(rest),
    "remote" => !matches!(
      rest.first().map(String::as_str),
      None | Some("show" | "get-url" | "-v" | "--verbose")
    ),
    "reflog" => !matches!(rest.first().map(String::as_str), None | Some("show")),
    "worktree" => rest.first().map(String::as_str) != Some("list"),
    "hash-object" => rest.iter().any(|arg| short_cluster_has(arg, HASH_WRITE_OPTIONS)),
    "stash" => !matches!(rest.first().map(String::as_str), Some("list" | "show")),
    _ => true,
  };
  writes.then(|| subcommand.clone())
}

/// Whether a `branch` or `tag` invocation writes: it names a write option, or it names a new ref without a listing
/// option.
fn ref_writes(args: &[String], write_options: &[&str], list_options: &[&str]) -> bool {
  let names_write = args.iter().any(|arg| {
    let option = option_name(arg);
    write_options.contains(&option) || short_cluster_has(arg, write_options)
  });
  let lists = args.iter().any(|arg| list_options.contains(&option_name(arg)));
  names_write || (!lists && args.iter().any(|arg| !arg.starts_with('-')))
}

/// Whether a `config` invocation writes: it names a write option, or it names two or more positional words (a key and
/// a value). A value option consumes the word after it.
fn config_writes(args: &[String]) -> bool {
  if args.iter().any(|arg| CONFIG_WRITE_OPTIONS.contains(&option_name(arg))) {
    return true;
  }
  let mut positional = 0;
  let mut index = 0;
  while let Some(arg) = args.get(index) {
    if CONFIG_VALUE_OPTIONS.contains(&arg.as_str()) {
      index += 2;
      continue;
    }
    if !arg.starts_with('-') {
      positional += 1;
    }
    index += 1;
  }
  positional >= 2
}

/// The option's name without its `=value`.
fn option_name(arg: &str) -> &str {
  arg.split_once('=').map_or(arg, |(name, _)| name)
}

/// Whether one short option cluster such as `-dv` names one of `options`, letter by letter.
fn short_cluster_has(arg: &str, options: &[&str]) -> bool {
  arg.starts_with('-')
    && !arg.starts_with("--")
    && arg.chars().skip(1).any(|letter| options.contains(&format!("-{letter}").as_str()))
}

#[cfg(test)]
mod tests {
  use super::*;

  fn writes(command: &str) -> Option<String> {
    let words: Vec<String> = command.split_whitespace().map(str::to_string).collect();
    writing_subcommand(&words[1..])
  }

  #[test]
  fn read_only_inspection_commands_do_not_write() {
    for command in [
      "git show HEAD",
      "git log -1",
      "git status --short",
      "git diff --stat",
      "git rev-parse HEAD",
      "git ls-remote origin",
      "git cat-file -p HEAD",
      "git rev-list HEAD",
      "git merge-base main HEAD",
      "git -C /repo show HEAD",
      "git --no-pager log",
      "git branch",
      "git branch --list 'feat/*'",
      "git branch --show-current",
      "git branch -a --contains HEAD",
      "git tag -l 'v*'",
      "git tag",
      "git config --get user.name",
      "git config user.name",
      "git config --list",
      "git remote -v",
      "git worktree list",
      "git stash list",
      "git --version",
      "git hash-object file",
      "git hash-object --no-filters --stdin",
      "git -C /repo hash-object -t blob file",
    ] {
      assert_eq!(writes(command), None, "{command}");
    }
  }

  #[test]
  fn mutating_git_subcommands_write() {
    for command in [
      "git fetch origin",
      "git pull",
      "git checkout main",
      "git switch -c x",
      "git reset --hard",
      "git add .",
      "git commit -m x",
      "git merge topic",
      "git rebase main",
      "git cherry-pick abc",
      "git clean -fd",
      "git tag v1",
      "git tag -d v1",
      "git branch newbranch",
      "git branch -D old",
      "git branch -f main HEAD",
      "git config user.name x",
      "git config --unset user.name",
      "git update-ref refs/x HEAD",
      "git gc",
      "git prune",
      "git push origin HEAD",
      "git remote add x y",
      "git diff --output=/work/out.patch",
      "git hash-object -w file",
      "git hash-object -tblob -w file",
      "git hash-object -wt blob file",
    ] {
      assert!(writes(command).is_some(), "{command}");
    }
  }
}
