use anyhow::Result;

pub enum Found<F> {
    /// Prefix `good` passed (0 is the target itself), prefix `bad` failed with `fail`.
    Culprit { good: usize, bad: usize, fail: F },
    /// The target fails with no queued item applied.
    BaseBroken(F),
}

/// Prefix n (the whole batch) failed with `fail`. Finds an adjacent passing and failing prefix.
/// `probe` verifies the given prefixes at once and returns one result per prefix, None for a pass.
/// Each round runs up to `jobs` probes, so the search takes log base jobs+1 of n rounds.
/// `hint` is the prefix that ends with the suspected item: a right guess ends the search in
/// one round, a wrong one costs that round and never the result.
pub fn search<F>(
    n: usize,
    fail: F,
    jobs: usize,
    base_green: bool,
    mut hint: Option<usize>,
    mut probe: impl FnMut(&[usize]) -> Result<Vec<Option<F>>>,
) -> Result<Found<F>> {
    let (mut good, mut bad, mut fail) = (0, n, fail);
    let mut base_known = base_green;
    while bad - good > 1 || !base_known {
        let room = jobs - usize::from(!base_known);
        let guess: Vec<usize> = hint.into_iter().flat_map(|k| [k - 1, k]).filter(|&p| good < p && p < bad).collect();
        let mut prefixes = if guess.is_empty() || guess.len() > room {
            picks(good, bad, room)
        } else {
            hint = None;
            guess
        };
        if !base_known {
            prefixes.insert(0, 0);
        }
        for (prefix, result) in prefixes.iter().copied().zip(probe(&prefixes)?) {
            match result {
                Some(f) if prefix == 0 => return Ok(Found::BaseBroken(f)),
                Some(f) => {
                    (bad, fail) = (prefix, f);
                    break;
                }
                None => good = prefix,
            }
        }
        base_known = true;
    }
    Ok(Found::Culprit { good, bad, fail })
}

/// Up to `count` prefixes strictly between `good` and `bad`, evenly spread, ascending.
fn picks(good: usize, bad: usize, count: usize) -> Vec<usize> {
    let open = bad - good - 1;
    if open <= count {
        return (good + 1..bad).collect();
    }
    (1..=count).map(|i| good + (bad - good) * i / (count + 1)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Items are bits of `bad`; `clash` is a pair that only fails when both are present.
    fn passes(set: &[usize], bad: u32, clash: Option<(usize, usize)>) -> bool {
        let poisoned = set.iter().any(|i| bad >> i & 1 == 1);
        let clashing = clash.is_some_and(|(a, b)| set.contains(&a) && set.contains(&b));
        !poisoned && !clashing
    }

    /// Runs the drain loop on a model: verify the batch, on failure search, land the passing
    /// prefix, quarantine the culprit, repeat. Returns (landed, quarantined, gate runs, rounds).
    fn drain(n: usize, jobs: usize, bad: u32, clash: Option<(usize, usize)>) -> (Vec<usize>, Vec<usize>, usize, usize) {
        drain_with(n, jobs, bad, clash, None)
    }

    /// `hint` is the item the first search suspects.
    fn drain_with(n: usize, jobs: usize, bad: u32, clash: Option<(usize, usize)>, mut hint: Option<usize>) -> (Vec<usize>, Vec<usize>, usize, usize) {
        let (mut landed, mut quarantined, mut runs, mut rounds) = (vec![], vec![], 0, 0);
        let mut queue: Vec<usize> = (0..n).collect();
        while !queue.is_empty() {
            let state = |prefix: usize| [&landed[..], &queue[..prefix]].concat();
            runs += 1;
            rounds += 1;
            if passes(&state(queue.len()), bad, clash) {
                landed.append(&mut queue);
                break;
            }
            let found = search(queue.len(), (), jobs, true, hint.take().map(|item| item + 1), |prefixes| {
                assert!(prefixes.len() <= jobs, "more probes than jobs");
                runs += prefixes.len();
                rounds += 1;
                Ok(prefixes.iter().map(|&p| (!passes(&state(p), bad, clash)).then_some(())).collect())
            })
            .unwrap();
            let Found::Culprit { good, bad: first_bad, .. } = found else { panic!("base is green") };
            assert_eq!(first_bad, good + 1, "culprit must be adjacent to a passing prefix");
            assert!(passes(&state(good), bad, clash), "landed an untested or failing prefix");
            assert!(!passes(&state(first_bad), bad, clash), "quarantined an innocent item");
            quarantined.push(queue.remove(good));
            landed.extend(queue.drain(..good));
        }
        (landed, quarantined, runs, rounds)
    }

    #[test]
    fn every_small_case_keeps_the_target_green_and_loses_no_item() {
        for n in 1..=6 {
            let clashes = (0..n).flat_map(|a| (a + 1..n).map(move |b| Some((a, b)))).chain([None]);
            for clash in clashes {
                for bad in 0..1u32 << n {
                    for jobs in 1..=4 {
                        let (landed, quarantined, _, _) = drain(n, jobs, bad, clash);
                        assert!(passes(&landed, bad, clash), "target not green: n={n} bad={bad:b} {clash:?}");
                        let mut all = [landed.clone(), quarantined.clone()].concat();
                        all.sort();
                        assert_eq!(all, (0..n).collect::<Vec<_>>(), "item lost or duplicated");
                        let innocent = (0..n).filter(|i| bad >> i & 1 == 0).count();
                        assert!(landed.len() >= innocent.saturating_sub(usize::from(clash.is_some())));
                    }
                }
            }
        }
    }

    #[test]
    fn a_right_guess_costs_two_gate_times_and_a_wrong_one_changes_no_result() {
        for culprit in 0..32 {
            let (landed, quarantined, runs, rounds) = drain_with(32, 2, 1 << culprit, None, Some(culprit));
            assert_eq!((landed.len(), quarantined), (31, vec![culprit]));
            // The batch, the guess, then the items behind the culprit.
            assert!(rounds <= 3 && runs <= 4, "culprit {culprit}: {rounds} rounds, {runs} runs");
        }
        for n in 1..=5 {
            for bad in 1..1u32 << n {
                for jobs in 1..=3 {
                    for guess in 0..n {
                        let guessed = drain_with(n, jobs, bad, None, Some(guess));
                        assert_eq!((&guessed.0, &guessed.1), (&drain(n, jobs, bad, None).0, &drain(n, jobs, bad, None).1));
                    }
                }
            }
        }
    }

    #[test]
    fn one_culprit_in_eight_costs_three_gate_times_with_enough_jobs() {
        for culprit in 0..8 {
            let (landed, quarantined, _, rounds) = drain(8, 7, 1 << culprit, None);
            assert_eq!((landed.len(), quarantined), (7, vec![culprit]));
            assert!(rounds <= 3, "culprit {culprit} took {rounds} rounds");
        }
    }

    #[test]
    fn sequential_search_stays_logarithmic() {
        for culprit in 0..8 {
            let (_, _, runs, _) = drain(8, 1, 1 << culprit, None);
            assert!(runs <= 1 + 3 + 1, "culprit {culprit} took {runs} runs");
        }
    }

    #[test]
    fn a_broken_target_is_reported_instead_of_a_culprit() {
        let found = search(3, "batch", 2, false, None, |prefixes| {
            Ok(prefixes.iter().map(|_| Some("probe")).collect())
        })
        .unwrap();
        assert!(matches!(found, Found::BaseBroken("probe")));
    }

    #[test]
    fn a_single_item_on_a_green_target_needs_no_probe() {
        let found = search(1, (), 4, true, None, |_| panic!("no probe expected")).unwrap();
        assert!(matches!(found, Found::Culprit { good: 0, bad: 1, .. }));
    }

    #[test]
    fn an_unknown_target_is_checked_before_blaming_a_single_item() {
        let mut probed = vec![];
        let found = search(1, (), 1, false, None, |prefixes| {
            probed.extend_from_slice(prefixes);
            Ok(vec![None])
        })
        .unwrap();
        assert_eq!(probed, [0]);
        assert!(matches!(found, Found::Culprit { good: 0, bad: 1, .. }));
    }
}
