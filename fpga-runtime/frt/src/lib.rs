mod aiesim;
mod cosim;
mod device;
mod dl;
mod error;
mod ffi;
mod host_frames;
mod instance;
mod ring;
mod shm_ffi;
mod vrt;
mod xrt;

#[cfg(test)]
#[path = "../../../tapa-core/tapa-ir/tests/common/checks.rs"]
mod checks;
#[cfg(test)]
#[path = "../../frt-cosim/tests/common/args.rs"]
mod fixtures;

pub use device::{BufferAccess, Device, HostBuffer};
pub use error::{FrtError, Result};
pub use instance::{open, Simulator};

pub(crate) use frt_shm::env_bool;

/// Nanoseconds elapsed since `started`, saturating at `u64::MAX`.
pub(crate) fn elapsed_ns(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Stop a simulator in its own process group, then reap its launcher.
/// The first signal lets a launcher relay cancellation to a separate session
/// (AI Engine) or a writer flush the waveform database (RTL).
pub(crate) fn terminate_simulator(
    child: &mut std::process::Child,
    signal: libc::c_int,
) -> Result<()> {
    let send = |signal| {
        // SAFETY: the unreaped child leads the simulator's process group.
        if unsafe { libc::killpg(child.id() as libc::pid_t, signal) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                tracing::warn!("failed to send signal {signal} to simulator process group: {err}");
            }
        }
    };
    send(signal);
    // The launcher may exit before its workers. Keep it unreaped throughout
    // the grace period so its process group ID cannot be reused.
    std::thread::sleep(std::time::Duration::from_secs(5));
    send(libc::SIGKILL);
    child.wait()?;
    Ok(())
}
