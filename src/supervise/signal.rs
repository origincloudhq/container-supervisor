//! Waiting for `SIGTERM`, the OS shutting down, on a thread of its own.

use std::io;
use std::mem::MaybeUninit;

fn term_set() -> libc::sigset_t {
    // SAFETY: `sigemptyset` initialises the set before `sigaddset` reads it.
    unsafe {
        let mut set = MaybeUninit::<libc::sigset_t>::uninit();
        libc::sigemptyset(set.as_mut_ptr());
        libc::sigaddset(set.as_mut_ptr(), libc::SIGTERM);
        set.assume_init()
    }
}

/// Blocks `SIGTERM` in this thread and in every thread it starts after this.
/// Called first thing in `main`, so no thread of the process takes the
/// signal's default action, which would end the supervisor with the container
/// still running.
pub fn block_term() -> io::Result<()> {
    let set = term_set();
    // SAFETY: `set` is initialised and the old mask is not wanted.
    let error = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error))
    }
}

/// Waits until `SIGTERM` arrives. The signal must be blocked ([`block_term`]).
pub fn wait_for_term() -> io::Result<()> {
    let set = term_set();
    let mut signal = 0;
    // SAFETY: `set` is initialised; `signal` is a valid place for the result.
    let error = unsafe { libc::sigwait(&set, &mut signal) };
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error))
    }
}
