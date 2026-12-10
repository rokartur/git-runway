use crate::state::Item;

#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// Items to verify together, each after the queued items it depends on.
    pub batch: Vec<String>,
    /// (item, the dependency it waits for).
    pub blocked: Vec<(String, String)>,
    pub cycles: Vec<String>,
}

/// `held` are ids that cannot land yet: failed items and worktrees with unsubmitted work.
pub fn plan(queue: &[Item], held: &[String], max: usize) -> Plan {
    let mut order: Vec<&Item> = queue.iter().collect();
    order.sort_by(|a, b| {
        b.priority.cmp(&a.priority).then(a.submitted_at.cmp(&b.submitted_at)).then(a.id.cmp(&b.id))
    });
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
    use crate::state::Priority;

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
        let plan = plan(&queue, &[], 8);
        assert_eq!(plan.batch, ["urgent", "old", "parent", "child"]);
        assert!(plan.blocked.is_empty() && plan.cycles.is_empty());
    }

    #[test]
    fn respects_the_batch_cap() {
        let queue = [item("a", 1, &[]), item("b", 2, &[]), item("c", 3, &[])];
        assert_eq!(plan(&queue, &[], 2).batch, ["a", "b"]);
    }

    #[test]
    fn holds_children_of_failed_items_while_siblings_go() {
        let queue = [item("child", 1, &["broken"]), item("grandchild", 2, &["child"]), item("free", 3, &[])];
        let plan = plan(&queue, &["broken".into()], 8);
        assert_eq!(plan.batch, ["free"]);
        assert_eq!(plan.blocked, [("child".into(), "broken".into()), ("grandchild".into(), "child".into())]);
    }

    #[test]
    fn a_landed_or_unknown_dependency_does_not_block() {
        let queue = [item("child", 1, &["landed-long-ago"])];
        assert_eq!(plan(&queue, &[], 8).batch, ["child"]);
    }

    #[test]
    fn reports_dependency_cycles() {
        let queue = [item("a", 1, &["b"]), item("b", 2, &["a"]), item("c", 3, &[])];
        let plan = plan(&queue, &[], 8);
        assert_eq!(plan.batch, ["c"]);
        assert_eq!(plan.cycles, ["a", "b"]);
    }
}
