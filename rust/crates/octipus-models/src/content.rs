//! What a model or embedding call carries, as the protection levels need it
//! (docs/PROTECTION-LEVELS.md): every call says it, so none can forget to.

/// The level of content nobody classified, and the highest there is.
pub const UNCLEAR: i64 = 4;

/// Where the content of a call comes from. The highest level of its sources
/// counts. The default is unclear: a call that does not say what it carries
/// is treated as the most sensitive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Content {
    level: i64,
    /// The conversations the call belongs to.
    sessions: Vec<String>,
    /// Conversations that stored text was written in.
    origins: Vec<String>,
    /// Documents, at the level each has when the call is made.
    documents: Vec<String>,
}

impl Default for Content {
    fn default() -> Self {
        Self::of_level(None)
    }
}

impl Content {
    /// Nothing that carries a level: the install's own texts, or what a user
    /// typed or saved outside any conversation.
    #[must_use]
    pub const fn unprotected() -> Self {
        Self {
            level: 1,
            sessions: Vec::new(),
            origins: Vec::new(),
            documents: Vec::new(),
        }
    }

    /// The document `id`, at the level it has when the call is made; one nobody
    /// classified is unclear.
    #[must_use]
    pub fn of_document(id: &str) -> Self {
        Self {
            documents: vec![id.to_owned()],
            ..Self::unprotected()
        }
    }

    /// Something with its own level, such as a document (`None`: unclear).
    #[must_use]
    pub fn of_level(level: Option<i64>) -> Self {
        Self {
            level: level
                .filter(|l| (1..=UNCLEAR).contains(l))
                .unwrap_or(UNCLEAR),
            ..Self::unprotected()
        }
    }

    /// The conversation `id`, at the level it has when the call is made. An
    /// empty id is no conversation.
    #[must_use]
    pub fn of_session(id: &str) -> Self {
        Self {
            sessions: Some(id.to_owned())
                .filter(|s| !s.is_empty())
                .into_iter()
                .collect(),
            ..Self::unprotected()
        }
    }

    /// Stored text that was written in the conversations `ids`. One that was
    /// deleted since is unclear.
    #[must_use]
    pub fn written_in(ids: impl IntoIterator<Item = String>) -> Self {
        Self {
            origins: joined(Vec::new(), ids.into_iter().filter(|s| !s.is_empty())),
            ..Self::unprotected()
        }
    }

    /// Both in one call.
    #[must_use]
    pub fn and(mut self, other: Self) -> Self {
        self.level = self.level.max(other.level);
        self.sessions = joined(self.sessions, other.sessions);
        self.origins = joined(self.origins, other.origins);
        self.documents = joined(self.documents, other.documents);
        self
    }

    /// The level known without looking at any conversation or document.
    #[must_use]
    pub const fn level(&self) -> i64 {
        self.level
    }

    /// The conversation the call belongs to.
    #[must_use]
    pub fn session(&self) -> Option<&str> {
        self.sessions.first().map(String::as_str)
    }

    /// The conversations the call belongs to.
    #[must_use]
    pub fn sessions(&self) -> &[String] {
        &self.sessions
    }

    /// The conversations its stored text was written in.
    #[must_use]
    pub fn origins(&self) -> &[String] {
        &self.origins
    }

    /// The documents it holds.
    #[must_use]
    pub fn documents(&self) -> &[String] {
        &self.documents
    }
}

/// `all` with those of `more` it lacks, each once.
fn joined(mut all: Vec<String>, more: impl IntoIterator<Item = String>) -> Vec<String> {
    for id in more {
        if !all.contains(&id) {
            all.push(id);
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_that_says_nothing_is_unclear_and_the_highest_source_counts() {
        assert_eq!(Content::default().level(), 4);
        assert_eq!(Content::of_level(None).level(), 4);
        assert_eq!(Content::of_level(Some(0)).level(), 4);
        let mixed = Content::of_level(Some(2))
            .and(Content::of_session("a"))
            .and(Content::of_level(Some(3)))
            .and(Content::written_in(["b".to_owned(), String::new()]));
        assert_eq!(mixed.level(), 3);
        assert_eq!(mixed.session(), Some("a"));
        assert_eq!(mixed.origins(), ["b".to_owned()]);
        assert_eq!(Content::of_session(""), Content::unprotected());
        // Saved again and again, a source counts once.
        let again = mixed.clone().and(mixed.clone()).and(mixed.clone());
        assert_eq!(again, mixed);
    }
}
