use std::{hint::black_box, mem::MaybeUninit, time::Instant};

const ROUNDS: u32 = 30_000_000;

#[derive(Clone, Copy, Debug)]
pub(super) struct Times {
    pub(super) wall_us: u64,
    pub(super) cpu_us: u64,
}

fn mix(rounds: u32) -> u64 {
    let mut state = black_box(0x6a09_e667_f3bc_c909u64);
    // Each round depends on the previous one, so this measures one core without
    // memory traffic from a working set or independent work to vectorize.
    for _ in 0..black_box(rounds) {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
    }
    black_box(state)
}

fn thread_cpu_us() -> Option<u64> {
    let mut time = MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: clock_gettime initializes the timespec on success.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) } != 0 {
        return None;
    }
    let time = unsafe { time.assume_init() };
    let seconds = u64::try_from(time.tv_sec).ok()?;
    let nanos = u64::try_from(time.tv_nsec).ok()?;
    seconds.checked_mul(1_000_000)?.checked_add(nanos / 1_000)
}

pub(super) fn measure() -> Option<Times> {
    let started_cpu = thread_cpu_us()?;
    let started_wall = Instant::now();
    mix(ROUNDS);
    let wall_us = u64::try_from(started_wall.elapsed().as_micros()).ok()?;
    let cpu_us = thread_cpu_us()?.checked_sub(started_cpu)?;
    (wall_us != 0 && cpu_us != 0).then_some(Times { wall_us, cpu_us })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_mix_and_nonzero_times() {
        assert_eq!(mix(10), 0xda2c_3998_23d9_0425);
        let times = measure().expect("CPU probe");
        assert!(times.wall_us > 0);
        assert!(times.cpu_us > 0);
    }
}
