//! Shell-style recall of submitted prompts with Up and Down.

/// Prompts submitted in this session, oldest first.
#[derive(Debug, Default)]
pub struct PromptHistory {
    entries: Vec<String>,
    /// Entry last put into the composer.
    cursor: Option<usize>,
    /// What was typed before browsing started.
    draft: String,
}

impl PromptHistory {
    pub fn push(&mut self, entry: &str) {
        self.cursor = None;
        if !entry.trim().is_empty() && self.entries.last().map(String::as_str) != Some(entry) {
            self.entries.push(entry.to_string());
        }
    }

    /// True while `input` is still a recalled entry. Editing it ends browsing, so the arrow
    /// keys go back to driving the completion menus.
    pub fn is_browsing(&self, input: &str) -> bool {
        self.cursor
            .is_some_and(|index| self.entries[index] == input)
    }

    /// The entry before the one shown, or the newest when not browsing.
    pub fn older(&mut self, input: &str) -> Option<String> {
        let index = match self.cursor {
            Some(index) if self.entries[index] == input => index.checked_sub(1)?,
            _ => {
                let newest = self.entries.len().checked_sub(1)?;
                self.draft = input.to_string();
                newest
            }
        };
        self.cursor = Some(index);
        Some(self.entries[index].clone())
    }

    /// The entry after the one shown; past the newest, the original draft.
    pub fn newer(&mut self, input: &str) -> Option<String> {
        if !self.is_browsing(input) {
            return None;
        }
        let next = self.cursor? + 1;
        if next < self.entries.len() {
            self.cursor = Some(next);
            Some(self.entries[next].clone())
        } else {
            self.cursor = None;
            Some(std::mem::take(&mut self.draft))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(entries: &[&str]) -> PromptHistory {
        let mut history = PromptHistory::default();
        entries.iter().for_each(|entry| history.push(entry));
        history
    }

    #[test]
    fn walks_back_and_forward_and_restores_the_draft() {
        let mut history = history(&["one", "two"]);
        assert_eq!(history.older("half typed").as_deref(), Some("two"));
        assert_eq!(history.older("two").as_deref(), Some("one"));
        assert_eq!(history.older("one"), None, "stops at the oldest");
        assert_eq!(history.newer("one").as_deref(), Some("two"));
        assert_eq!(history.newer("two").as_deref(), Some("half typed"));
        assert_eq!(history.newer("half typed"), None);
    }

    #[test]
    fn editing_a_recalled_entry_ends_browsing() {
        let mut history = history(&["one", "two"]);
        history.older("");
        assert!(history.is_browsing("two"));
        assert!(!history.is_browsing("two!"));
        assert_eq!(history.newer("two!"), None);
        assert_eq!(history.older("two!").as_deref(), Some("two"));
        assert_eq!(history.newer("two").as_deref(), Some("two!"));
    }

    #[test]
    fn skips_blank_and_repeated_entries() {
        let mut history = history(&["one", "one", "  "]);
        assert_eq!(history.older("").as_deref(), Some("one"));
        assert_eq!(history.older("one"), None);
    }
}
