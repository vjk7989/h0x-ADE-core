//! Files the command itself makes, so that running or sending one is judged by what went into it.
//! The file on disk is only used for files the command did not write.

use super::paths::secret_file;
use super::walk::Walk;
use std::rc::Rc;

const MAX_FILES: usize = 1000;

/// What is known about a file the command made.
#[derive(Clone, Debug, Default)]
pub(super) struct Made {
    /// Its text, when known.
    pub text: Option<Rc<str>>,
    /// A copy of this file, whose text is the one on disk.
    pub from: Option<String>,
    pub secret: bool,
    pub download: bool,
}

impl Walk<'_> {
    /// Records a write to `path`; a second write adds to the first, as `>>` would.
    pub(super) fn note(&mut self, path: String, mut made: Made) {
        if let Some(old) = self.made.get(&path) {
            made.secret |= old.secret;
            made.download |= old.download;
            if let Some(before) = &old.text {
                made.text = made.text.and_then(|after| {
                    let size = before.len() + after.len();
                    (size <= self.bytes).then(|| {
                        self.bytes -= size;
                        Rc::from(format!("{before}{after}"))
                    })
                });
            }
        } else if self.made.len() >= MAX_FILES {
            self.unreadable = true;
            return;
        }
        self.made.insert(path, made);
    }

    /// What a copy of `path` holds.
    pub(super) fn copied(&self, path: &str) -> Made {
        self.made.get(path).cloned().unwrap_or_else(|| Made {
            from: Some(path.to_string()),
            secret: secret_file(path, self.place),
            ..Made::default()
        })
    }

    /// Does `path` hold a password or key?
    pub(super) fn tainted(&self, path: &str) -> bool {
        secret_file(path, self.place) || self.made.get(path).is_some_and(|m| m.secret)
    }

    pub(super) fn downloaded(&self, path: &str) -> bool {
        self.made.get(path).is_some_and(|m| m.download)
    }

    /// The text of the file at `path`, when it can be read.
    pub(super) fn text_of(&self, path: &str) -> Option<Rc<str>> {
        match self.made.get(path) {
            Some(made) => {
                made.text.clone().or_else(|| made.from.as_deref().and_then(|f| (self.script)(f)).map(Into::into))
            }
            None => (self.script)(path).map(Into::into),
        }
    }
}
