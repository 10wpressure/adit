use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

/// Each case gets its own seed so a failing input can be replayed directly.
pub(crate) fn cases(mut run: impl FnMut(u64, &mut StdRng)) {
    let start = std::time::Instant::now();
    let (first, count) = std::env::var("ADIT_FUZZ_SEED").map_or((0, 10_000), |seed| {
        (
            seed.parse::<u64>().expect("ADIT_FUZZ_SEED must be a u64"),
            1,
        )
    });
    for offset in 0..count {
        let seed = first.wrapping_add(offset);
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| {
            run(seed, &mut StdRng::seed_from_u64(seed));
        })) {
            eprintln!("Replay with ADIT_FUZZ_SEED={seed}");
            resume_unwind(panic);
        }
    }
    eprintln!("{count} inputs in {:.2?}", start.elapsed());
}

pub(crate) fn mutate(rng: &mut StdRng, corpus: &[&[u8]], tokens: &[&[u8]]) -> Vec<u8> {
    let mut bytes = corpus[rng.random_range(0..corpus.len())].to_vec();
    for _ in 0..rng.random_range(0..=8) {
        let start = rng.random_range(0..=bytes.len());
        let end = start + rng.random_range(0..=(bytes.len() - start).min(8));
        if rng.random() {
            let token = tokens[rng.random_range(0..tokens.len())];
            bytes.splice(start..end, token.iter().copied());
        } else {
            bytes.splice(
                start..end,
                (0..rng.random_range(0..=8)).map(|_| rng.random::<u8>()),
            );
        }
    }
    bytes
}
