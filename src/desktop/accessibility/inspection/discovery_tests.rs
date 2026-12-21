use super::*;

fn path(id: usize) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("/n{id}")).unwrap()
}

#[test]
fn unlabelled_wrappers_do_not_hide_a_small_branch_beside_a_wide_one() {
    // No Collection support or landmarks. The compact branch can be on
    // either side. Complete batches before queuing children, as in a scan.
    for width in [MAX_RESULTS + 1, 100, MAX_NODES] {
        for depth in 1..MAX_DEPTH {
            for roots in [[0, 1], [1, 0]] {
                let mut pending = Frontier::new(MAX_NODES, HashSet::new());
                pending.enqueue(1, roots.map(path).to_vec(), &[], None);
                let mut ranked = Vec::new();
                let mut compact = None;
                let mut visited = 0;
                while visited < MAX_NODES && !pending.nodes.is_empty() {
                    let batch: Vec<_> = (0..SCAN_CONCURRENCY.min(MAX_NODES - visited))
                        .filter_map(|_| pending.pop())
                        .collect();
                    visited += batch.len();
                    for (cost, node) in batch {
                        let id: usize = node.path.as_str()[2..].parse().unwrap();
                        if id == 0 {
                            let list = (0..width).map(|n| path(depth + n + 1)).collect();
                            pending.enqueue(cost, list, &[], None);
                        } else if id < depth {
                            pending.enqueue(cost, vec![path(id + 1)], &[], None);
                        } else {
                            if id == depth {
                                compact = Some(ranked.len());
                            }
                            ranked.push((true, false, cost, ranked.len()));
                        }
                    }
                    assert!(pending.nodes.len() <= MAX_NODES);
                }
                let mut partial = None;
                let selected = fit_results(ranked, |_| None, &mut partial);
                assert!(selected.contains(&compact.expect("small branch was starved")));
                assert_eq!(selected.len(), MAX_RESULTS);
                assert!(partial.is_some());
            }
        }
    }
}

#[test]
fn truncation_preserves_focus_and_complete_context_even_with_shared_parents() {
    let mut ranked: Vec<_> = (0..MAX_RESULTS).map(|i| (true, false, 1, i)).collect();
    let group = MAX_RESULTS;
    let row = group + 1;
    let first = row + 1;
    let second = row + 2;
    ranked.extend([(false, false, 500, first), (true, false, 1, second)]);
    let parent = |i| match i {
        i if i == row => Some(group),
        i if i == first || i == second => Some(row),
        _ => None,
    };
    let mut partial = Some("time_limit");
    let selected = fit_results(ranked, parent, &mut partial);
    assert!(selected.contains(&first));
    assert!(selected.contains(&group) && selected.contains(&row));
    assert_eq!(selected.len(), MAX_RESULTS);
    assert_eq!(partial, Some("time_limit"));

    // A second child of the same row consumes only one additional slot.
    let siblings = vec![(true, false, 1, first), (true, false, 1, second)];
    let mut partial = None;
    let selected = fit_results(siblings, parent, &mut partial);
    assert_eq!(selected, HashSet::from([group, row, first, second]));
    assert!(partial.is_none());
}

#[test]
fn a_late_provider_hint_can_displace_ordinary_work_in_a_full_queue() {
    let mut queue = Frontier::new(2, HashSet::from([path(3)]));
    assert!(queue.enqueue(1, vec![path(1), path(2)], &[], None));
    assert!(!queue.enqueue(u64::MAX, vec![path(3), path(4)], &[], None));
    assert_eq!(queue.pop().unwrap().1.path, path(3));
    assert_eq!(queue.pop().unwrap().1.path, path(1));
    assert!(queue.pop().is_none());
}
