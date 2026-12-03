//! The power-loss fuzz with fixed choices, as the fast check beside the
//! `power_loss` fuzz target.

// Miri runs only the tests that reach unsafe code, and this file reaches none.
#![cfg(not(miri))]

#[path = "power_loss_fuzz/model.rs"]
mod model;

use model::{Choices, Mode, run};

const STEPS: usize = 100;
const SEED: u64 = 3;

/// Choices drawn from a seeded generator, for a fixed number of steps.
struct Seeded {
    state: u64,
    steps: usize,
}

impl Choices for Seeded {
    fn next_step(&mut self) -> bool {
        let more = self.steps > 0;
        self.steps = self.steps.saturating_sub(1);
        more
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state % limit
    }
}

fn fuzz(block_size: u32, mode: Mode) {
    let choices = Seeded {
        state: SEED.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
        steps: STEPS,
    };
    run(choices, block_size, mode);
}

#[test]
fn synchronous_commits_survive_random_power_losses() {
    fuzz(1024, Mode::Synchronous);
    fuzz(4096, Mode::Synchronous);
}

#[test]
fn sealed_commits_survive_random_power_losses() {
    fuzz(1024, Mode::Sealed);
    fuzz(4096, Mode::Sealed);
}

#[test]
fn background_commits_survive_random_power_losses() {
    fuzz(1024, Mode::Background);
    fuzz(4096, Mode::Background);
}
