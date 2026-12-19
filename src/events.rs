use std::collections::{HashMap, HashSet};
use std::mem;

#[derive(Default)]
struct Block {
    kind: Option<Kind>,
    id: Option<u32>,
    node: Option<bool>,
}

enum Kind {
    Added,
    Changed,
    Removed,
}

#[derive(Default)]
pub struct Tracker {
    block: Block,
    // pw-mon sometimes omits the type on changes and removals.
    nodes: HashMap<u32, bool>,
    pub inert_ids: HashSet<u32>,
}

impl Tracker {
    pub fn line(&mut self, line: &str) -> bool {
        if line.starts_with(char::is_whitespace) {
            if let Some(id) = line
                .strip_prefix("\tid:")
                .and_then(|s| s.trim().parse().ok())
            {
                self.block.id = Some(id);
            } else if let Some(ty) = line.strip_prefix("\ttype:") {
                self.block.node = Some(ty.trim().starts_with("PipeWire:Interface:Node"));
            }
            return false;
        }
        let block = mem::take(&mut self.block);
        self.block.kind = match line {
            "added:" => Some(Kind::Added),
            "changed:" => Some(Kind::Changed),
            "removed:" => Some(Kind::Removed),
            _ => None,
        };

        let Some(id) = block.id else {
            return match block.kind {
                Some(Kind::Added) => block.node == Some(true),
                Some(Kind::Changed) => block.node.unwrap_or(true),
                Some(Kind::Removed) => true,
                None => false,
            };
        };
        match block.kind {
            Some(Kind::Added) => {
                self.inert_ids.remove(&id); // PipeWire can reuse a removed ID.
                let node = block.node.unwrap_or(false);
                self.nodes.insert(id, node);
                node
            }
            Some(Kind::Removed) => {
                let node = self.nodes.remove(&id);
                !self.inert_ids.remove(&id) && node.unwrap_or(true)
            }
            Some(Kind::Changed) => {
                !self.inert_ids.contains(&id)
                    && block
                        .node
                        .or_else(|| self.nodes.get(&id).copied())
                        .unwrap_or(true)
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(tracker: &mut Tracker, lines: &str) -> bool {
        let mut hit = false;
        for line in lines.split('\n') {
            hit |= tracker.line(line);
        }
        hit
    }

    #[test]
    fn client_churn_inert_nodes_and_id_reuse() {
        let mut tracker = Tracker::default();
        assert!(!event(
            &mut tracker,
            "added:\n\tid: 1\n\ttype: PipeWire:Interface:Client/3\n"
        ));
        assert!(!event(&mut tracker, "changed:\n\tid: 1\n"));
        assert!(!event(&mut tracker, "removed:\n\tid: 1\n"));
        assert!(event(&mut tracker, "changed:\n\tid: 1\n"));
        let add = "added:\n\tid: 1\n\ttype: PipeWire:Interface:Node/3\n";
        assert!(event(&mut tracker, add));
        tracker.inert_ids.insert(1);
        assert!(!event(&mut tracker, "changed:\n\tid: 1\n"));
        assert!(!event(&mut tracker, "removed:\n\tid: 1\n"));
        tracker.inert_ids.insert(1);
        assert!(event(&mut tracker, add));
        assert!(event(&mut tracker, "changed:\n\tid: 1\n"));
    }

    #[test]
    fn header_also_finishes_previous_block() {
        let mut tracker = Tracker::default();
        assert!(!tracker.line("changed:"));
        assert!(tracker.line("added:"));
        assert!(!tracker.line(""));
    }
}
