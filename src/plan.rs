use crate::state::{Item, Priority};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// Items to verify together, each after the queued items it depends on.
    pub batch: Vec<String>,
    /// (item, the dependency it waits for).
    pub blocked: Vec<(String, String)>,
    pub cycles: Vec<String>,
}

/// `held` are ids that cannot land yet: failed items and worktrees with unsubmitted work.
pub fn plan(queue: &[Item], held: &[String], max: usize, urgent_window_secs: Option<u64>) -> Plan {
    let mut order: Vec<&Item> = queue.iter().collect();
    // A fixed head start keeps the order stable across batches and restarts.
    // Without a window the two priority classes stay strictly separate.
    let rank = |item: &Item| {
        let normal = item.priority == Priority::Normal;
        let delay = if normal { urgent_window_secs.unwrap_or_default() } else { 0 };
        (normal && urgent_window_secs.is_none(), u128::from(item.submitted_at) + u128::from(delay), item.submitted_at)
    };
    order.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.id.cmp(&b.id)));
    let mut plan = Plan::default();
    if order.iter().all(|item| item.after.is_empty()) {
        plan.batch = order.iter().take(max).map(|item| item.id.clone()).collect();
        return plan;
    }

    // Indices are in priority order. When a parent lands in the plan, only
    // its children can become ready. A failed parent never releases its edge.
    let index: HashMap<_, _> = order.iter().enumerate().map(|(i, item)| (&item.id, i)).collect();
    let held: HashSet<_> = held.iter().collect();
    let mut children = vec![vec![]; order.len()];
    let mut remaining = vec![0usize; order.len()];
    let mut ready = BinaryHeap::new();
    for (i, item) in order.iter().enumerate() {
        for dep in &item.after {
            if let Some(&parent) = index.get(dep) {
                children[parent].push(i);
            } else if !held.contains(dep) {
                continue;
            }
            remaining[i] += 1;
        }
        if remaining[i] == 0 {
            ready.push(Reverse(i));
        }
    }
    while plan.batch.len() < max {
        let Some(Reverse(i)) = ready.pop() else { break };
        plan.batch.push(order[i].id.clone());
        for &child in &children[i] {
            remaining[child] -= 1;
            if remaining[child] == 0 {
                ready.push(Reverse(child));
            }
        }
    }
    if plan.batch.len() == max || plan.batch.len() == order.len() {
        return plan;
    }

    let cycles = cycle_members(&children, &remaining, &order, &index);
    for (i, item) in order.iter().enumerate() {
        if remaining[i] == 0 {
            continue;
        }
        if cycles[i] {
            plan.cycles.push(item.id.clone());
            continue;
        }
        // A parent already in the batch cannot be the reason this item waits.
        let on = item.after.iter().find(|dep| held.contains(*dep)).or_else(|| {
            item.after.iter().find(|dep| index.get(*dep).is_some_and(|&j| remaining[j] > 0))
        });
        if let Some(on) = on {
            plan.blocked.push((item.id.clone(), on.clone()));
        }
    }
    plan
}

/// Kosaraju's two passes distinguish a cycle from tasks waiting on it.
/// Both walks use explicit stacks so deeply stacked branches cannot overflow.
fn cycle_members(children: &[Vec<usize>], remaining: &[usize], order: &[&Item], index: &HashMap<&String, usize>) -> Vec<bool> {
    let mut seen = vec![false; order.len()];
    let mut finished = Vec::new();
    let mut stack = Vec::new();
    for root in 0..order.len() {
        if remaining[root] == 0 || seen[root] {
            continue;
        }
        stack.push((root, false));
        while let Some((i, exiting)) = stack.pop() {
            if exiting {
                finished.push(i);
            } else if !seen[i] {
                seen[i] = true;
                stack.push((i, true));
                stack.extend(children[i].iter().map(|&child| (child, false)));
            }
        }
    }

    let mut cycles = vec![false; order.len()];
    let mut component = Vec::new();
    for root in finished.into_iter().rev() {
        if !seen[root] {
            continue;
        }
        seen[root] = false;
        component.clear();
        component.push(root);
        let mut cursor = 0;
        while cursor < component.len() {
            let i = component[cursor];
            cursor += 1;
            for dep in &order[i].after {
                if let Some(&parent) = index.get(dep) {
                    if seen[parent] {
                        seen[parent] = false;
                        component.push(parent);
                    }
                }
            }
        }
        if component.len() > 1 || children[root].contains(&root) {
            for &i in &component {
                cycles[i] = true;
            }
        }
    }
    cycles
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, at: u64, after: &[&str]) -> Item {
        Item {
            id: id.into(),
            submitted_at: at,
            after: after.iter().map(|d| d.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn orders_by_priority_then_age_and_keeps_parents_first() {
        let mut urgent = item("urgent", 9, &[]);
        urgent.priority = Priority::High;
        let queue = [item("child", 1, &["parent"]), item("parent", 2, &[]), item("old", 0, &[]), urgent];
        let plan = plan(&queue, &[], 8, None);
        assert_eq!(plan.batch, ["urgent", "old", "parent", "child"]);
        assert!(plan.blocked.is_empty() && plan.cycles.is_empty());
    }

    #[test]
    fn urgent_window_bounds_overtaking_even_across_single_item_batches() {
        let mut urgent = item("fast", 400, &[]);
        urgent.priority = Priority::High;
        let queue = [item("old", 100, &[]), item("recent", 101, &[]), urgent];
        assert_eq!(plan(&queue, &[], 3, None).batch, ["fast", "old", "recent"]);
        assert_eq!(plan(&queue, &[], 3, Some(300)).batch, ["old", "fast", "recent"]);
        assert_eq!(plan(&queue, &[], 1, Some(300)).batch, ["old"]);
        assert_eq!(plan(&queue[1..], &[], 1, Some(300)).batch, ["fast"]);
        assert_eq!(plan(&queue, &[], 3, Some(0)).batch, ["old", "recent", "fast"]);
    }

    #[test]
    fn a_priority_window_never_bypasses_a_parent_or_a_failure() {
        let mut urgent = item("child", 20, &["parent"]);
        urgent.priority = Priority::High;
        let queue = [urgent, item("parent", 10, &["base"]), item("other", 11, &[])];
        assert_eq!(plan(&queue, &[], 3, Some(60)).batch, ["parent", "child", "other"]);
        let held = plan(&queue, &["base".into()], 3, Some(60));
        assert_eq!(held.batch, ["other"]);
        assert_eq!(held.blocked.len(), 2);
    }

    #[test]
    fn respects_the_batch_cap() {
        let queue = [item("a", 1, &[]), item("b", 2, &[]), item("c", 3, &[])];
        assert_eq!(plan(&queue, &[], 2, None).batch, ["a", "b"]);
    }

    #[test]
    fn holds_children_of_failed_items_while_siblings_go() {
        let queue = [item("child", 1, &["broken"]), item("grandchild", 2, &["child"]), item("free", 3, &[])];
        let plan = plan(&queue, &["broken".into()], 8, None);
        assert_eq!(plan.batch, ["free"]);
        assert_eq!(plan.blocked, [("child".into(), "broken".into()), ("grandchild".into(), "child".into())]);
    }

    #[test]
    fn a_landed_or_unknown_dependency_does_not_block() {
        let queue = [item("child", 1, &["landed-long-ago"])];
        assert_eq!(plan(&queue, &[], 8, None).batch, ["child"]);
    }

    #[test]
    fn reports_the_unresolved_parent_even_when_a_ready_parent_comes_first() {
        let queue = [item("ready", 1, &[]), item("waiting", 2, &["broken"]), item("merge", 3, &["ready", "waiting"])];
        let result = plan(&queue, &["broken".into()], 8, None);
        assert_eq!(result.batch, ["ready"]);
        assert_eq!(result.blocked, [("waiting".into(), "broken".into()), ("merge".into(), "waiting".into())]);
    }

    #[test]
    fn separates_cycles_from_their_descendants_and_failed_dependencies() {
        let queue = [
            item("child", 0, &["b", "self"]),
            item("a", 1, &["b", "failed"]),
            item("b", 2, &["a"]),
            item("self", 3, &["self"]),
            item("free", 4, &[]),
        ];
        let result = plan(&queue, &["failed".into()], 8, None);
        assert_eq!(result.batch, ["free"]);
        assert_eq!(result.cycles, ["a", "b", "self"]);
        assert_eq!(result.blocked, [("child".into(), "b".into())]);
    }

    #[test]
    fn handles_deep_stacks_without_recursion() {
        let mut queue = vec![item("0", 0, &["failed"])];
        for i in 1..10_000 {
            queue.push(item(&i.to_string(), i, &[&(i - 1).to_string()]));
        }
        let result = plan(&queue, &["failed".into()], usize::MAX, None);
        assert_eq!(result.blocked.len(), queue.len());
        assert!(result.cycles.is_empty());
        assert_eq!(plan(&queue, &[], usize::MAX, None).batch.len(), queue.len());
    }

    #[test]
    fn reports_dependency_cycles() {
        let queue = [item("a", 1, &["b"]), item("b", 2, &["a"]), item("c", 3, &[])];
        let plan = plan(&queue, &[], 8, None);
        assert_eq!(plan.batch, ["c"]);
        assert_eq!(plan.cycles, ["a", "b"]);
    }
}
