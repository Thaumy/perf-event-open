use std::cell::UnsafeCell;
use std::io::Result;
use std::os::fd::BorrowedFd;
use std::sync::atomic::AtomicU64;
use std::{ptr, slice};

use iter::{CowIter, Iter};
use ring_buf::RingBuf;

use super::mmap::Mmap;
use crate::ffi::Metadata;

pub mod iter;
mod ring_buf;

/// AUX tracer.
///
/// AUX tracer is used to export high-bandwidth data streams to user space, such as
/// instruction flow traces. Not all hardware supports this feature.
///
/// # Examples
///
/// ```rust
/// use std::fs::read_to_string;
/// use std::sync::mpsc::channel;
/// use std::thread;
/// use std::time::Duration;
///
/// use perf_event_open::config::{Opts, Target};
/// use perf_event_open::count::Counter;
/// use perf_event_open::event::dp::DynamicPmu;
///
/// let (tid_tx, tid_rx) = channel();
/// thread::spawn(move || {
///     tid_tx.send(unsafe { libc::gettid() }).unwrap();
///     loop {
///         std::hint::spin_loop();
///     }
/// });
///
/// // Intel PT
/// let ty = read_to_string("/sys/bus/event_source/devices/intel_pt/type");
/// # if ty.is_err() {
/// #     return;
/// # }
///
/// let event = DynamicPmu {
///     ty: ty.unwrap().lines().next().unwrap().parse().unwrap(),
///     config: 0,
///     config1: 0,
///     config2: 0,
///     config3: 0,
/// };
/// let target = Target::task(tid_rx.recv().unwrap() as _).unwrap();
/// let opts = Opts::default();
///
/// let counter = Counter::new(event, target, opts).unwrap();
/// let sampler = counter.sampler(10).unwrap();
/// let aux = sampler.aux_tracer(10).unwrap();
///
/// counter.enable().unwrap();
/// thread::sleep(Duration::from_millis(1));
/// counter.disable().unwrap();
///
/// for it in sampler.iter().unwrap() {
///     println!("{:-?}", it);
/// }
///
/// let mut aux_iter = aux.iter().unwrap();
/// while let Some(it) = aux_iter.next(None) {
///     let bytes = it.len();
///     println!("{:.2} KB", bytes as f64 / 1000.0);
/// }
/// ```
///
/// Since `linux-4.1`: <https://github.com/torvalds/linux/commit/45bfb2e50471abbbfd83d40d28c986078b0d24ff>
pub struct AuxTracer<'a> {
    aux_tracer_alive: *mut bool,
    tail: &'a AtomicU64,
    head: &'a AtomicU64,
    mmap: Mmap,
    perf: BorrowedFd<'a>,
    iter_alive: UnsafeCell<bool>,
}

impl<'a> AuxTracer<'a> {
    pub(crate) unsafe fn new(
        aux_tracer_alive: *mut bool,
        perf: BorrowedFd<'a>,
        metadata: *mut Metadata,
        exp: u8,
    ) -> Result<Self> {
        #[cfg(feature = "linux-4.1")]
        return {
            use std::io::Error;
            use std::os::fd::AsFd;
            use std::ptr::addr_of_mut;

            use crate::ffi::PAGE_SIZE;

            let Some(len) = 2_usize
                .checked_pow(exp as u32)
                .and_then(|n| n.checked_mul(*PAGE_SIZE))
            else {
                return Err(Error::other("allocation size overflow"));
            };
            let aux_offset = unsafe { (*metadata).data_offset + (*metadata).data_size };
            unsafe { (*metadata).aux_size = len as _ };
            unsafe { (*metadata).aux_offset = aux_offset };

            let mmap = Mmap::new(perf.as_fd(), len, aux_offset as _)?;
            let tail = unsafe { AtomicU64::from_ptr(addr_of_mut!((*metadata).aux_tail)) };
            let head = unsafe { AtomicU64::from_ptr(addr_of_mut!((*metadata).aux_head)) };

            Ok(Self {
                aux_tracer_alive,
                tail,
                head,
                mmap,
                perf,
                iter_alive: UnsafeCell::new(false),
            })
        };
        #[cfg(not(feature = "linux-4.1"))]
        return {
            let _ = aux_tracer_alive;
            let _ = perf;
            let _ = metadata;
            let _ = exp;
            Err(std::io::ErrorKind::Unsupported.into())
        };
    }

    /// Get an iterator of the AUX area.
    ///
    /// There could be only up to one iterator over the AUX tracer simultaneously,
    /// or this will return `None`.
    pub fn iter(&self) -> Option<Iter<'_>> {
        // `Self` and `CowIter` are guaranteed to run on the same thread,
        // so there is no data race.
        let iter_alive = self.iter_alive.get();
        if unsafe { ptr::replace(iter_alive, true) } {
            return None;
        }

        let rb = {
            let rb_ptr = self.mmap.as_ptr().cast::<UnsafeCell<u8>>();
            let rb_len = self.mmap.len();
            let rb_alloc = unsafe { slice::from_raw_parts(rb_ptr, rb_len) };

            RingBuf::new(rb_alloc, self.tail, self.head)
        };

        Some(Iter(CowIter {
            rb,
            perf: self.perf,
            alive: iter_alive,
        }))
    }
}

impl Drop for AuxTracer<'_> {
    fn drop(&mut self) {
        unsafe { *self.aux_tracer_alive = false };
    }
}
