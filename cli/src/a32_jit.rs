//! The JIT line of the 32-bit boards' report (Orange Pi One, Tinker Board).

/// The cores' JIT counters, summed: blocks compiled, block runs, blocks dropped by code writes,
/// and the guest instructions that ran in compiled code against those interpreted since the
/// JIT was turned on or a snapshot was restored (instructions that compiled code hands to the
/// interpreter count as compiled).
pub(crate) fn report(tag: &str, cpus: &[arm_a32::Cpu]) {
    if let Some(l) = line(tag, cpus.iter().filter_map(|c| Some((c.jit_stats()?, c.jit_insns()?)))) {
        eprintln!("{l}");
    }
}

fn line(tag: &str, cores: impl Iterator<Item = ((u64, u64, u64), (u64, u64))>) -> Option<String> {
    let (mut blocks, mut runs, mut dropped, mut all, mut compiled, mut n) = (0, 0, 0, 0, 0, 0);
    for ((b, r, d), (a, c)) in cores {
        (blocks, runs, dropped, all, compiled, n) = (blocks + b, runs + r, dropped + d, all + a, compiled + c, n + 1);
    }
    let interpreted = all.saturating_sub(compiled);
    (n > 0).then(|| {
        format!(
            "[{tag}] JIT: {blocks} blocks compiled, {runs} runs, {dropped} dropped by code writes; {compiled} instructions compiled, {interpreted} interpreted ({:.2}%)",
            interpreted as f64 * 100.0 / all.max(1) as f64
        )
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn jit_line() {
        assert_eq!(super::line("t", std::iter::empty()), None);
        let l = super::line("t", [((3, 10, 1), (1000, 900)), ((2, 5, 0), (500, 490))].into_iter()).unwrap();
        assert_eq!(l, "[t] JIT: 5 blocks compiled, 15 runs, 1 dropped by code writes; 1390 instructions compiled, 110 interpreted (7.33%)");
        // nothing run yet (a snapshot just restored)
        let l = super::line("t", [((0, 0, 0), (0, 0))].into_iter()).unwrap();
        assert!(l.ends_with("0 instructions compiled, 0 interpreted (0.00%)"), "{l}");
    }
}
