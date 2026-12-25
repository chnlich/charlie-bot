//! The watched targets of one trigger, grouped into the local, remote, SLURM and login waits that they need.

use charliebot_store::trigger_files::{
  LOCAL_PID_KIND, REMOTE_PID_KIND, SLURM_JOB_KIND, WatchTarget,
};

use super::model::{GithubWatch, LocalPid, LoginWatch, RemotePid, SlurmJob, WaitGroup};

/// Whether one watch target reaches a remote host, and so gains the end fields on its `trigger_fired` line.
pub(super) fn has_remote_target(targets: &[WatchTarget]) -> bool {
  targets.iter().any(|target| {
    matches!(target, WatchTarget::RemotePid { .. } | WatchTarget::SlurmJob { host: Some(_), .. })
  })
}

pub(super) fn local_pid(target: &WatchTarget) -> Option<LocalPid> {
  match target {
    WatchTarget::LocalPid { pid, exit_file, log, pid_start } => Some(LocalPid {
      kind: LOCAL_PID_KIND.to_string(),
      pid: *pid,
      exit_file: exit_file.clone(),
      log: log.clone(),
      pid_start: pid_start.clone(),
    }),
    WatchTarget::RemotePid { .. }
    | WatchTarget::SlurmJob { .. }
    | WatchTarget::Login { .. }
    | WatchTarget::GithubTests { .. } => None,
  }
}

pub(super) fn remote_pid(target: &WatchTarget) -> Option<RemotePid> {
  match target {
    WatchTarget::RemotePid { host, pid, exit_file, log, pid_start } => Some(RemotePid {
      kind: REMOTE_PID_KIND.to_string(),
      host: host.clone(),
      pid: *pid,
      exit_file: exit_file.clone(),
      log: log.clone(),
      pid_start: pid_start.clone(),
    }),
    WatchTarget::LocalPid { .. }
    | WatchTarget::SlurmJob { .. }
    | WatchTarget::Login { .. }
    | WatchTarget::GithubTests { .. } => None,
  }
}

pub(super) fn slurm_job(target: &WatchTarget) -> Option<SlurmJob> {
  match target {
    WatchTarget::SlurmJob { host, job_id } => {
      Some(SlurmJob { kind: SLURM_JOB_KIND.to_string(), host: host.clone(), job_id: *job_id })
    }
    WatchTarget::LocalPid { .. }
    | WatchTarget::RemotePid { .. }
    | WatchTarget::Login { .. }
    | WatchTarget::GithubTests { .. } => None,
  }
}

pub(super) fn login_watch(target: &WatchTarget) -> Option<LoginWatch> {
  match target {
    WatchTarget::Login { name } => Some(LoginWatch { name: name.clone() }),
    WatchTarget::LocalPid { .. }
    | WatchTarget::RemotePid { .. }
    | WatchTarget::SlurmJob { .. }
    | WatchTarget::GithubTests { .. } => None,
  }
}

pub(super) fn github_watch(target: &WatchTarget) -> Option<GithubWatch> {
  match target {
    WatchTarget::GithubTests { repo, at } => {
      Some(GithubWatch { repo: repo.clone(), at: at.clone() })
    }
    WatchTarget::LocalPid { .. }
    | WatchTarget::RemotePid { .. }
    | WatchTarget::SlurmJob { .. }
    | WatchTarget::Login { .. } => None,
  }
}

pub(super) fn wait_groups(targets: &[WatchTarget]) -> Vec<WaitGroup> {
  let mut groups = Vec::new();
  for target in targets {
    let existing = groups.iter().position(|group: &WaitGroup| group.accepts(target));
    if let Some(index) = existing {
      groups[index].push(target);
      continue;
    }
    match target {
      WatchTarget::LocalPid { .. } => {
        groups.push(WaitGroup::Local(vec![local_pid(target).expect("local target variant")]))
      }
      WatchTarget::RemotePid { .. } => {
        groups.push(WaitGroup::Remote(vec![remote_pid(target).expect("remote target variant")]))
      }
      WatchTarget::SlurmJob { .. } => {
        groups.push(WaitGroup::Slurm(vec![slurm_job(target).expect("SLURM target variant")]))
      }
      WatchTarget::Login { .. } => {
        groups.push(WaitGroup::Login(vec![login_watch(target).expect("login target variant")]))
      }
      WatchTarget::GithubTests { .. } => groups
        .push(WaitGroup::GithubTests(vec![github_watch(target).expect("GitHub target variant")])),
    }
  }
  groups
}

impl WaitGroup {
  fn accepts(&self, target: &WatchTarget) -> bool {
    matches!((self, target), (Self::Local(_), WatchTarget::LocalPid { .. }))
      || matches!((self, target), (Self::Remote(_), WatchTarget::RemotePid { .. }))
      || matches!((self, target), (Self::Slurm(_), WatchTarget::SlurmJob { .. }))
      || matches!((self, target), (Self::Login(_), WatchTarget::Login { .. }))
      || matches!((self, target), (Self::GithubTests(_), WatchTarget::GithubTests { .. }))
  }

  fn push(&mut self, target: &WatchTarget) {
    match (self, target) {
      (Self::Local(targets), WatchTarget::LocalPid { .. }) => {
        targets.push(local_pid(target).expect("local target variant"))
      }
      (Self::Remote(targets), WatchTarget::RemotePid { .. }) => {
        targets.push(remote_pid(target).expect("remote target variant"))
      }
      (Self::Slurm(targets), WatchTarget::SlurmJob { .. }) => {
        targets.push(slurm_job(target).expect("SLURM target variant"))
      }
      (Self::Login(targets), WatchTarget::Login { .. }) => {
        targets.push(login_watch(target).expect("login target variant"))
      }
      (Self::GithubTests(targets), WatchTarget::GithubTests { .. }) => {
        targets.push(github_watch(target).expect("GitHub target variant"))
      }
      _ => unreachable!("target was matched to its wait group"),
    }
  }
}
