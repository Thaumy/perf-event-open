use std::os::fd::OwnedFd;
use std::sync::Arc;

// Monitor all tasks on all CPUs is invalid:
// https://github.com/torvalds/linux/blob/v6.13/kernel/events/core.c#L12186
// Monitor a cgroup on all CPUs is invalid:
// https://github.com/torvalds/linux/blob/v6.13/kernel/events/core.c#L12791

/// Event target, the task (or cgroup) and CPU to monitor.
///
/// The kernel does not support monitoring all tasks on all CPUs,
/// or a cgroup on all CPUs.
#[derive(Clone)]
pub struct Target {
    pub(crate) task_or_cgrp: TaskOrCgrp,
    pub(crate) cpu: i32,
}

#[derive(Clone)]
pub(crate) enum TaskOrCgrp {
    Task(i32),
    Cgrp(Arc<OwnedFd>),
}

impl Target {
    /// Monitor the sepcified `tid` on all CPUs.
    ///
    /// `tid = 0` indicates the current thread.
    ///
    /// Returns `None` when `tid` is greater than `i32::MAX`.
    pub fn task(tid: u32) -> Option<Self> {
        if tid > i32::MAX as _ {
            return None;
        }
        Some(Self {
            task_or_cgrp: TaskOrCgrp::Task(tid as _),
            cpu: -1,
        })
    }

    /// Monitor the current task on all CPUs.
    ///
    /// This is same to [`Target::task`] when `tid = 0`.
    pub fn current_task() -> Self {
        Self {
            task_or_cgrp: TaskOrCgrp::Task(0),
            cpu: -1,
        }
    }

    /// Monitor the sepcified `tid` on `cpu`.
    ///
    /// `tid = 0` indicates the current thread.
    ///
    /// Returns `None` when `tid` or `cpu` is greater than `i32::MAX`.
    pub fn task_on_cpu(tid: u32, cpu: u32) -> Option<Self> {
        if tid > i32::MAX as _ || cpu > i32::MAX as _ {
            return None;
        }
        Some(Self {
            task_or_cgrp: TaskOrCgrp::Task(tid as _),
            cpu: cpu as _,
        })
    }

    /// Monitor the current task on `cpu`.
    ///
    /// This is same to [`Target::task_on_cpu`] when `tid = 0`.
    ///
    /// Returns `None` when `cpu` is greater than `i32::MAX`.
    pub fn current_task_on_cpu(cpu: u32) -> Option<Self> {
        if cpu > i32::MAX as _ {
            return None;
        }
        Some(Self {
            task_or_cgrp: TaskOrCgrp::Task(0),
            cpu: cpu as _,
        })
    }

    /// Monitor the cgroup identified by `cgroup_fd` on `cpu`.
    ///
    /// For instance, if the cgroup to monitor is called test, then a file descriptor
    /// opened on `/dev/cgroup/test` should be passed (assuming cgroupfs is mounted
    /// on `/dev/cgroup`).
    ///
    /// cgroup monitoring is available only for system-wide events
    /// and may therefore require extra permissions.
    ///
    /// Returns `None` when `cpu` is greater than `i32::MAX`.
    pub fn cgroup_on_cpu(cgroup_fd: OwnedFd, cpu: u32) -> Option<Self> {
        if cpu > i32::MAX as _ {
            return None;
        }
        Some(Self {
            task_or_cgrp: TaskOrCgrp::Cgrp(Arc::new(cgroup_fd)),
            cpu: cpu as _,
        })
    }

    /// Monitor all tasks on the sepcified `cpu`.
    ///
    /// Returns `None` when `cpu` is greater than `i32::MAX`.
    pub fn cpu(cpu: u32) -> Option<Self> {
        if cpu > i32::MAX as _ {
            return None;
        }
        Some(Self {
            task_or_cgrp: TaskOrCgrp::Task(-1),
            cpu: cpu as _,
        })
    }
}
