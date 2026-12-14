//! Standalone CPU microbenchmark for the resource-tracker bit iterator.
//! rustc -O scripts/bench-sparse-tracker.rs -o artifacts/bench-sparse-tracker.exe
use std::{hint::black_box, time::Instant};

fn dense(words: &[usize], size: usize) -> impl Iterator<Item = usize> + '_ {
    words
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, word)| word != 0)
        .flat_map(move |(i, mut word)| {
            let start = i * usize::BITS as usize;
            let end = (start + usize::BITS as usize).min(size);
            (start..end).filter(move |_| {
                let active = word & 1 != 0;
                word >>= 1;
                active
            })
        })
}

fn sparse(words: &[usize], size: usize) -> impl Iterator<Item = usize> + '_ {
    words
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, word)| word != 0)
        .flat_map(move |(i, mut word)| {
            let start = i * usize::BITS as usize;
            std::iter::from_fn(move || {
                if word == 0 {
                    return None;
                }
                let index = start + word.trailing_zeros() as usize;
                word &= word - 1;
                (index < size).then_some(index)
            })
        })
}

fn hybrid(words: &[usize], size: usize) -> impl Iterator<Item = usize> + '_ {
    words
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, word)| word != 0)
        .flat_map(move |(i, mut word)| {
            let start = i * usize::BITS as usize;
            let mut cursor = start;
            let end = (start + usize::BITS as usize).min(size);
            let sparse = word.count_ones() <= 16;
            std::iter::from_fn(move || {
                if sparse {
                    if word == 0 {
                        return None;
                    }
                    let index = start + word.trailing_zeros() as usize;
                    word &= word - 1;
                    return (index < size).then_some(index);
                }
                while cursor < end && word != 0 {
                    let index = cursor;
                    cursor += 1;
                    let active = word & 1 != 0;
                    word >>= 1;
                    if active {
                        return Some(index);
                    }
                }
                None
            })
        })
}

enum Selected<A, B> {
    Dense(A),
    Sparse(B),
}
impl<A: Iterator<Item = usize>, B: Iterator<Item = usize>> Iterator for Selected<A, B> {
    type Item = usize;
    #[inline]
    fn next(&mut self) -> Option<usize> {
        match self {
            Self::Dense(a) => a.next(),
            Self::Sparse(b) => b.next(),
        }
    }
    #[inline]
    fn fold<T, F: FnMut(T, usize) -> T>(self, init: T, f: F) -> T {
        match self {
            Self::Dense(a) => a.fold(init, f),
            Self::Sparse(b) => b.fold(init, f),
        }
    }
}

fn selected(words: &[usize], size: usize) -> impl Iterator<Item = usize> + '_ {
    words
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, word)| word != 0)
        .flat_map(move |(i, mut word)| {
            let start = i * usize::BITS as usize;
            if word.count_ones() <= 16 {
                Selected::Sparse(std::iter::from_fn(move || {
                    if word == 0 {
                        return None;
                    }
                    let index = start + word.trailing_zeros() as usize;
                    word &= word - 1;
                    (index < size).then_some(index)
                }))
            } else {
                let end = (start + usize::BITS as usize).min(size);
                Selected::Dense((start..end).filter(move |_| {
                    let active = word & 1 != 0;
                    word >>= 1;
                    active
                }))
            }
        })
}

fn main() {
    const WORDS: usize = 1024;
    const ROUNDS: usize = 2048;
    let width = usize::BITS as usize;
    for count in [1, 4, 16, 32, 64] {
        let words: Vec<_> = (0..WORDS)
            .map(|i| {
                let mut word = 0usize;
                for j in 0..count.min(width) {
                    word |= 1usize << ((i.wrapping_mul(13) + j) % width);
                }
                word
            })
            .collect();
        let size = WORDS * width - 3;
        assert_eq!(
            dense(&words, size).collect::<Vec<_>>(),
            sparse(&words, size).collect::<Vec<_>>()
        );
        assert_eq!(
            dense(&words, size).collect::<Vec<_>>(),
            hybrid(&words, size).collect::<Vec<_>>()
        );
        assert_eq!(
            dense(&words, size).collect::<Vec<_>>(),
            selected(&words, size).collect::<Vec<_>>()
        );
        let mut results = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for mode in [0, 1, 2, 3, 3, 2, 1, 0, 2, 0, 3, 1] {
            let started = Instant::now();
            let mut total = 0usize;
            for _ in 0..ROUNDS {
                let input = black_box(words.as_slice());
                let n = match mode {
                    0 => sum(dense(input, size)),
                    1 => sum(sparse(input, size)),
                    2 => sum(hybrid(input, size)),
                    _ => sum(selected(input, size)),
                };
                total = total.wrapping_add(black_box(n));
            }
            black_box(total);
            results[mode].push(started.elapsed().as_secs_f64() * 1000.0);
        }
        for timings in &mut results {
            timings.sort_by(f64::total_cmp);
        }
        println!(
            "active_per_word={count} dense_ms={:.3} sparse_ms={:.3} hybrid_ms={:.3} selected_ms={:.3} selected_speedup={:.3}",
            results[0][1],
            results[1][1],
            results[2][1],
            results[3][1],
            results[0][1] / results[3][1]
        );
    }
}

fn sum(iter: impl Iterator<Item = usize>) -> usize {
    let mut result = 0usize;
    for index in iter {
        result = result.wrapping_add(index);
    }
    result
}
