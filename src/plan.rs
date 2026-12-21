use crate::state::{Item, Priority};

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
    let waits = |dep: &String| held.contains(dep) || queue.iter().any(|i| &i.id == dep);

    let mut plan = Plan::default();
    while plan.batch.len() < max {
        let ready = order.iter().find(|item| {
            !plan.batch.contains(&item.id)
                && item.after.iter().all(|dep| plan.batch.contains(dep) || !waits(dep))
        });
        let Some(item) = ready else { break };
        plan.batch.push(item.id.clone());
    }
    if plan.batch.len() == max {
        return plan;
    }

    for item in order {
        if plan.batch.contains(&item.id) {
            continue;
        }
        if in_cycle(queue, item) {
            plan.cycles.push(item.id.clone());
            continue;
        }
        let on = item.after.iter().find(|dep| held.contains(*dep)).or(item.after.iter().find(|dep| waits(dep)));
        if let Some(on) = on {
            plan.blocked.push((item.id.clone(), on.clone()));
        }
    }
    plan
}

fn in_cycle(queue: &[Item], start: &Item) -> bool {
    let mut stack: Vec<&str> = start.after.iter().map(String::as_str).collect();
    let mut seen: Vec<&str> = vec![];
    while let Some(dep) = stack.pop() {
        if dep == start.id {
            return true;
        }
        if seen.contains(&dep) {
            continue;
        }
        seen.push(dep);
        if let Some(item) = queue.iter().find(|i| i.id == dep) {
            stack.extend(item.after.iter().map(String::as_str));
        }
    }
    false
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
    fn reports_dependency_cycles() {
        let queue = [item("a", 1, &["b"]), item("b", 2, &["a"]), item("c", 3, &[])];
        let plan = plan(&queue, &[], 8, None);
        assert_eq!(plan.batch, ["c"]);
        assert_eq!(plan.cycles, ["a", "b"]);
    }
}
