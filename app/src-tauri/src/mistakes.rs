//! Counting one mistake across talks: when a single slip becomes a card suggestion, and when it is forgotten.

/// A mistake seen in this many different talks becomes a suggestion.
pub const REPEAT_THRESHOLD: i64 = 2;

/// A candidate not seen again for this many of the learner's talks is deleted. Counted in talks,
/// not days, so a pause in practice erases nothing.
pub const EXPIRY_TALKS: i64 = 20;

/// Text compared as one mistake: lower case, punctuation removed, white space collapsed.
/// Different wordings are not merged.
pub fn normalise(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_case_spaces_and_punctuation() {
        assert_eq!(normalise("  I   am AGREE! "), "i am agree");
        assert_eq!(normalise("I am, agree."), "i am agree");
        assert_eq!(normalise("Я согласен?"), "я согласен");
    }

    #[test]
    fn different_wordings_stay_different() {
        assert_ne!(normalise("I am agree"), normalise("I agree am"));
    }

    #[test]
    fn punctuation_only_is_empty() {
        assert_eq!(normalise(" ?! "), "");
    }
}
