// The agent-kill kernel rule: a sender inside charliebot-agents.slice may signal only a target in the same
// charliebot-sess-* cgroup. Signal 0 always passes, and a sender outside the slice is unaffected. The slice name
// and the placement of each session cgroup directly under it come from rust/crates/infra/core/src/cgroup.rs; a
// unit test fails when they differ. scripts/systemd/agent-kill.sh build compiles this file into the object that
// charliebot-agent-kill.service loads at boot.
#include "vmlinux.h"
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>
#include <bpf/bpf_core_read.h>

#define EPERM 1
char LICENSE[] SEC("license") = "GPL";

const char SLICE[] = "charliebot-agents.slice";

// session_of returns the kernfs id of the cgroup directly under the agents slice on the task's path: a session's
// charliebot-sess-* cgroup, or a scope that a tmux pane or a unit placed in the slice, each its own group. It
// returns the slice's own id for a task in the slice itself and 0 for a task outside the slice. The walk goes at
// most 16 cgroups up.
static __always_inline u64 session_of(struct task_struct *t)
{
	struct cgroup *c = BPF_CORE_READ(t, cgroups, dfl_cgrp);
	u64 id = 0;
	for (int i = 0; i < 16 && c; i++) {
		char name[sizeof(SLICE)] = {};
		bpf_probe_read_kernel_str(name, sizeof(name), BPF_CORE_READ(c, kn, name));
		if (!bpf_strncmp(name, sizeof(SLICE), SLICE))
			return id ? id : BPF_CORE_READ(c, kn, id);
		id = BPF_CORE_READ(c, kn, id);
		struct cgroup_subsys_state *p = BPF_CORE_READ(c, self.parent);
		c = p ? container_of(p, struct cgroup, self) : NULL;
	}
	return 0;
}

SEC("lsm/task_kill")
int BPF_PROG(agent_kill, struct task_struct *p, struct kernel_siginfo *info, int sig,
	     const struct cred *cred, int ret)
{
	u64 mine, theirs;
	if (ret || !sig)
		return ret;
	mine = session_of(bpf_get_current_task_btf());
	if (!mine || mine == session_of(p))
		return 0;
	bpf_printk("agent_kill refused pid=%d sig=%d target=%d",
		   (int)(bpf_get_current_pid_tgid() >> 32), sig, BPF_CORE_READ(p, pid));
	return -EPERM;
}
