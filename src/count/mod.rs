use std::borrow::Borrow;
use std::cell::UnsafeCell;
use std::ffi::CStr;
use std::io::{self, Error, ErrorKind, Result};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::{ptr, slice};

use super::sample::Sampler;
use crate::config::attr::from;
use crate::config::{Opts, Target, TaskOrCgrp};
use crate::event::Event;
use crate::ffi::{bindings as b, syscall, Attr};

pub mod group;
mod stat;

pub use stat::*;

/// Event counter.
///
/// Linux has many performance events to help developers identify performance issues
/// with their programs. The [`perf_event_open`](https://man7.org/linux/man-pages/man2/perf_event_open.2.html)
/// system call exposes the performance event subsystem for us to monitor these
/// events.
///
/// This type is the core of utilizing `perf_event_open`, which provides the
/// event counting functionality of `perf_event_open`, similar to the
/// `perf stat` command.
///
/// # Permission
///
/// Access to performance monitoring and observability operations needs
/// `CAP_PERFMON` or `CAP_SYS_ADMIN` Linux capability, or consider adjusting
/// `/proc/sys/kernel/perf_event_paranoid` for users without these capabilities.
///
/// Possible values:
/// - -1: Allow use of (almost) all events by all users. Ignore mlock limit
///   after `perf_event_mlock_kb` without `CAP_IPC_LOCK`.
/// - \>= 0: Disallow raw and ftrace function tracepoint access.
/// - \>= 1: Disallow CPU event access.
/// - \>= 2: Disallow kernel profiling.
///
/// To make the adjusted `perf_event_paranoid` setting permanent, preserve it in
/// `/etc/sysctl.conf` (e.g., `kernel.perf_event_paranoid = <setting>`).
///
/// # Examples
///
/// ```rust
/// use perf_event_open::config::{Cpu, Opts, Proc};
/// use perf_event_open::count::Counter;
/// use perf_event_open::event::hw::Hardware;
///
/// // Count retired instructions on current process, all CPUs.
/// let event = Hardware::Instr;
/// let target = (Proc::CURRENT, Cpu::ALL);
/// let counter = Counter::new(event, target, Opts::default()).unwrap();
///
/// counter.enable().unwrap(); // Start the counter.
/// fn fib(n: usize) -> usize {
///     match n {
///         0 => 0,
///         1 => 1,
///         n => fib(n - 1) + fib(n - 2),
///     }
/// }
/// std::hint::black_box(fib(30));
/// counter.disable().unwrap(); // Stop the counter.
///
/// let instrs = counter.stat().unwrap().count;
/// println!("{} instructions retired", instrs);
/// ```
pub struct Counter {
    pub(crate) target: Target,
    pub(crate) attr: UnsafeCell<Attr>,
    pub(crate) perf: Arc<OwnedFd>,
    pub(crate) read_buf: UnsafeCell<Box<[u64]>>,
}

impl Counter {
    /// Creates a new event counter.
    pub fn new(
        event: impl TryInto<Event, Error = io::Error>,
        target: Target,
        opts: impl Borrow<Opts>,
    ) -> Result<Self> {
        let attr = from(event.try_into()?.0, opts.borrow())?;
        let (tid_or_cgroup_fd, flags) = match &target.task_or_cgrp {
            TaskOrCgrp::Task(tid) => (*tid, b::PERF_FLAG_FD_CLOEXEC),
            TaskOrCgrp::Cgrp(fd) => (
                fd.as_raw_fd(),
                b::PERF_FLAG_FD_CLOEXEC | b::PERF_FLAG_PID_CGROUP,
            ),
        };
        let perf = syscall!(
            perf_event_open,
            &attr,
            tid_or_cgroup_fd,
            target.cpu,
            -1,
            flags as u64
        )?;

        let read_buf = {
            // Now there is only one event in the group, if in the future this counter
            // becomes the group leader, `CounterGroup::add` will allocate a new
            // buffer if `PERF_FORMAT_GROUP` is enabled.
            let size = Stat::read_buf_size(1, attr.read_format);
            // `size` must be a multiple of 8 bytes; otherwise, `div_ceil` must be used.
            vec![0; size / size_of::<u64>()].into_boxed_slice()
        };

        Ok(Self {
            target,
            attr: UnsafeCell::new(attr),
            perf: Arc::new(perf),
            read_buf: UnsafeCell::new(read_buf),
        })
    }

    /// Enables all counters created by the current process.
    pub fn enable_all() -> Result<()> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        return crate::ffi::linux_syscall::prctl(libc::PR_TASK_PERF_EVENTS_ENABLE);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        return Err(ErrorKind::Unsupported.into());
    }

    /// Disables all counters created by the current process.
    pub fn disable_all() -> Result<()> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        return crate::ffi::linux_syscall::prctl(libc::PR_TASK_PERF_EVENTS_DISABLE);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        return Err(ErrorKind::Unsupported.into());
    }

    /// Create a sampler for this counter.
    ///
    /// The sampler needs a ring buffer to store metadata and records,
    /// and 1 + 2^`exp` pages will be allocated for this.
    ///
    /// A counter cannot have multiple samplers simultaneously.
    /// Attempting to create a new sampler while the previous one is still active
    /// will result in [`ErrorKind::AlreadyExists`].
    pub fn sampler(&self, exp: u8) -> Result<Sampler> {
        if Arc::strong_count(&self.perf) > 1 {
            // The kernel allows creating multiple samplers for a counter.
            // These samplers share the same ring buffer in kernel space
            // and require the same mmap length.
            //
            // Multiple samplers will result in an unsound `Send` impl, samplers
            // from different threads will race on the drop of COW chunks, which
            // may set the ring buffer head backwards.
            //
            // We prohibit creating multiple samplers for the same counter to
            // avoid data races. Creating multiple samplers on the same counter
            // is rarely useful, and the `Send` impl (which we provide)
            // is much more valuable.
            let error = "There is already a sampler attached to this counter.";
            return Err(Error::new(ErrorKind::AlreadyExists, error));
        }

        // We only change the attr fields related to event config,
        // which are not used in `Parser::from_attr`.
        let attr = unsafe { &*self.attr.get() };
        Sampler::new(Arc::clone(&self.perf), attr, exp)
    }

    /// Returns the file handle opened by [`perf_event_open`](https://man7.org/linux/man-pages/man2/perf_event_open.2.html)
    /// system call for the current event.
    ///
    /// This might be useful if we want to interact with the handle directly.
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.perf.as_fd()
    }

    /// Returns the event ID.
    ///
    /// The event ID is a globally incremented ID used to distinguish the
    /// results of different counters.
    ///
    /// This is the same as [`Stat::id`], [`SiblingStat::id`] and [`RecordId::id`][crate::sample::record::RecordId::id].
    pub fn id(&self) -> Result<u64> {
        let mut id = 0;

        let id_addr = ptr::from_mut(&mut id) as u64;
        syscall!(
            unsafe,
            ioctl_arg,
            self.perf.as_fd(),
            b::PERF_IOC_OP_ID as u64,
            id_addr
        )?;

        Ok(id)
    }

    /// Enable counter.
    ///
    /// Counter will start to accumulate event counts.
    pub fn enable(&self) -> Result<()> {
        syscall!(
            unsafe,
            ioctl_arg,
            self.perf.as_fd(),
            b::PERF_IOC_OP_ENABLE as u64,
            0
        )?;
        Ok(())
    }

    /// Disable counter.
    ///
    /// Counter will stop to accumulate event counts.
    pub fn disable(&self) -> Result<()> {
        syscall!(
            unsafe,
            ioctl_arg,
            self.perf.as_fd(),
            b::PERF_IOC_OP_DISABLE as u64,
            0
        )?;
        Ok(())
    }

    /// Clear event count.
    ///
    /// This will only clear the event counts in the statistics, other fields
    /// (such as `time_enabled`) are not affected.
    pub fn clear_count(&self) -> Result<()> {
        syscall!(
            unsafe,
            ioctl_arg,
            self.perf.as_fd(),
            b::PERF_IOC_OP_RESET as u64,
            0
        )?;
        Ok(())
    }

    /// Returns counter statistics.
    ///
    /// Returns an [`UnexpectedEof`][ErrorKind::UnexpectedEof] error
    /// if the event is in an error state, for example a pinned event
    /// that could not be scheduled onto the CPU.
    pub fn stat(&self) -> Result<Stat> {
        let buf = {
            // There could be at most one reference to `read_buf` simultaneously,
            // because `Counter` is not `Sync`.
            let buf = unsafe { &mut *self.read_buf.get() };
            let buf_ptr = buf.as_mut_ptr() as *mut _;
            let buf_size = size_of_val(buf.as_ref());
            unsafe { slice::from_raw_parts_mut(buf_ptr, buf_size) }
        };

        let n: Result<usize> = syscall!(read, self.perf.as_fd(), buf);
        // https://github.com/torvalds/linux/blob/v6.13/kernel/events/core.c#L5799
        if n? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        let ptr = buf.as_ptr();

        // We only change the attr fields related to event config, there is
        // nothing about `read_format`.
        let read_format = unsafe { &*self.attr.get() }.read_format;
        let stat = unsafe { Stat::from_ptr(ptr, read_format) };

        Ok(stat)
    }

    /// Attach a BPF program to an existing kprobe tracepoint event.
    ///
    /// The argument is a BPF program file that was created by a previous
    /// [`bpf`](https://man7.org/linux/man-pages/man2/bpf.2.html) system call.
    ///
    /// Since `linux-4.1`: <https://github.com/torvalds/linux/commit/2541517c32be2531e0da59dfd7efc1ce844644f5>
    pub fn attach_bpf(&self, fd: BorrowedFd<'_>) -> Result<()> {
        #[cfg(feature = "linux-4.1")]
        {
            let fd = fd.as_raw_fd();
            syscall!(
                unsafe,
                ioctl_arg,
                self.perf.as_fd(),
                b::PERF_IOC_OP_SET_BPF as u64,
                fd as u64,
            )?;
            Ok(())
        }
        #[cfg(not(feature = "linux-4.1"))]
        return {
            let _ = fd;
            Err(ErrorKind::Unsupported.into())
        };
    }

    /// Queries BPF programs attached to the existing kprobe tracepoint event
    /// and returns their IDs.
    ///
    /// If the buffer is not large enough to contain all IDs, it also indicates
    /// how many IDs were lost.
    ///
    /// Since `linux-4.16`: <https://github.com/torvalds/linux/commit/f371b304f12e31fe30207c41ca7754564e0ea4dc>
    pub fn query_bpf(&self, buf_len: u32) -> Result<(Box<[u32]>, Option<u32>)> {
        #[cfg(feature = "linux-4.16")]
        return {
            use std::mem::{transmute, MaybeUninit};

            // struct perf_event_query_bpf {
            //     u32 ids_len;
            //     u32 prog_cnt;
            //     u32 ids[0];
            // }

            let ids_len = buf_len;
            let buf_len = 2_usize.saturating_add(ids_len as _);
            let mut buf = vec![MaybeUninit::uninit(); buf_len].into_boxed_slice();
            // It's impossible to overflow the buffer when ids_len + 2 > usize::MAX,
            // because the machine can never have that many memory addresses.
            buf[0] = MaybeUninit::new(ids_len); // set `ids_len`

            let buf_addr = buf.as_mut_ptr() as u64;
            match syscall!(
                unsafe,
                ioctl_arg,
                self.perf.as_fd(),
                b::PERF_IOC_OP_QUERY_BPF as u64,
                buf_addr,
            ) {
                Ok::<i32, _>(_) => {
                    let prog_cnt = unsafe { buf[1].assume_init() };

                    // https://github.com/torvalds/linux/blob/v6.13/kernel/bpf/core.c#L2731
                    if ids_len == 0 {
                        return Ok((Box::new([]), Some(prog_cnt).filter(|n| *n > 0)));
                    }

                    let ids: Box<[_]> = buf[2..2 + (prog_cnt as usize)].into();
                    let ids = unsafe { transmute::<Box<_>, Box<[u32]>>(ids) };

                    Ok((ids, None))
                }
                #[cfg(any(target_os = "linux", target_os = "android"))]
                Err(e) => {
                    let option = e.raw_os_error();

                    // `option` is always `Some` since `Error` is constructed
                    // by `ioctl_arg` via `Error::last_os_error`.
                    let errno = unsafe { option.unwrap_unchecked() };

                    if errno == libc::ENOSPC {
                        let prog_cnt = unsafe { buf[1].assume_init() };

                        let ids: Box<[_]> = buf[2..].into();
                        let ids = unsafe { transmute::<Box<_>, Box<[u32]>>(ids) };

                        return Ok((ids, Some(prog_cnt - ids_len)));
                    }

                    Err(e)
                }
                #[cfg(not(any(target_os = "linux", target_os = "android")))]
                Err(e) => Err(e),
            }
        };
        #[cfg(not(feature = "linux-4.16"))]
        return {
            let _ = buf_len;
            Err(ErrorKind::Unsupported.into())
        };
    }

    /// Set an ftrace filter on a tracing event or an address filter on a supported PMU event.
    pub fn set_filter(&self, filter: &CStr) -> Result<()> {
        // The following ioctl op simply copies the filter bytes to
        // kernel space, so it does not violate immutability.
        let filter_addr = filter.as_ptr() as u64;
        syscall!(
            unsafe,
            ioctl_arg,
            self.perf.as_fd(),
            b::PERF_IOC_OP_SET_FILTER as u64,
            filter_addr
        )?;
        Ok(())
    }

    /// Switch to another event.
    ///
    /// This allows modifying an existing event without the overhead of closing and
    /// reopening a new counter.
    ///
    /// Currently this is supported only for breakpoint events.
    ///
    /// Since `linux-4.17`: <https://github.com/torvalds/linux/commit/32ff77e8cc9e66cc4fb38098f64fd54cc8f54573>
    pub fn switch_to<E>(&self, event: E) -> Result<()>
    where
        E: TryInto<Event, Error = io::Error>,
    {
        #[cfg(feature = "linux-4.17")]
        {
            let Event(event_cfg): Event = event.try_into()?;

            // We can only access `self.attr` within the same thread,
            // so there is no data race.
            //
            // We will only change fields related to the event config.
            // This will not break any consumers or states, since these fields
            // are never used elsewhere after the counter is initialized.
            //
            // The following ioctl just copies the modified attr to kernel space,
            // so we don't have to worry about the mutable reference.
            let attr = unsafe { &mut *self.attr.get() };
            attr.type_ = event_cfg.ty;
            attr.config = event_cfg.config;
            attr.__bindgen_anon_3.config1 = event_cfg.config1;
            attr.__bindgen_anon_4.config2 = event_cfg.config2;
            #[cfg(feature = "linux-6.3")]
            (attr.config3 = event_cfg.config3);
            attr.bp_type = event_cfg.bp_type;

            let attr_addr = ptr::from_mut(attr) as u64;
            syscall!(
                unsafe,
                ioctl_arg,
                self.perf.as_fd(),
                b::PERF_IOC_OP_MODIFY_ATTRS as u64,
                attr_addr
            )?;

            Ok(())
        }
        #[cfg(not(feature = "linux-4.17"))]
        return {
            let _ = event;
            Err(ErrorKind::Unsupported.into())
        };
    }
}
