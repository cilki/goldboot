//! Interactive configuration of OS types.
//!
//! OS and option types describe the questions they need answered through a
//! [`Prompter`] instead of talking to a terminal, because the terminal belongs
//! to the `goldboot init` client on the other side of the HTTP API. The
//! registry answers each request by replaying every answer the client has
//! collected so far (see [`ReplayPrompter`]), which keeps the exchange
//! stateless.

use anyhow::{Result, bail};
use goldboot::registry::protocol::{PromptAnswer, PromptQuestion};
use std::collections::VecDeque;

/// Asks the user questions on behalf of a [`Prompt`] implementation.
pub trait Prompter {
    /// Ask for a line of text.
    fn input(&mut self, prompt: &str, default: Option<&str>, allow_empty: bool) -> Result<String>;

    /// Ask for a secret, optionally making the user type it twice.
    fn password(&mut self, prompt: &str, confirm: bool) -> Result<String>;

    /// Ask a yes/no question.
    fn confirm(&mut self, prompt: &str, default: bool) -> Result<bool>;

    /// Ask the user to pick one of `items`; returns its index.
    fn select(&mut self, prompt: &str, items: &[String], default: usize) -> Result<usize>;

    /// Show a message before the next question, e.g. to explain why the last
    /// answer was rejected.
    fn notify(&mut self, message: &str);
}

/// Prompt the user for additional information about a configuration value.
///
/// The default asks nothing, for values that are only ever configured in
/// `goldboot.ron`.
pub trait Prompt {
    fn prompt(&mut self, _prompter: &mut dyn Prompter) -> Result<()> {
        Ok(())
    }
}

/// An option that isn't set by default is left out without asking.
impl<T: Prompt> Prompt for Option<T> {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        match self {
            Some(value) => value.prompt(prompter),
            None => Ok(()),
        }
    }
}

/// Ask the user to pick one of `items`, labelled by their `Display` form. The
/// first is the default.
pub fn select_from<T: ToString + Copy>(
    prompter: &mut dyn Prompter,
    prompt: &str,
    items: &[T],
) -> Result<T> {
    let labels: Vec<String> = items.iter().map(|i| i.to_string()).collect();
    Ok(items[prompter.select(prompt, &labels, 0)?])
}

/// A [`Prompter`] fed from a fixed list of answers. Once the answers run out,
/// the question that could not be answered is recorded in `pending` and the
/// prompt is aborted with an error.
#[derive(Default)]
pub struct ReplayPrompter {
    answers: VecDeque<PromptAnswer>,
    /// The first question there was no answer for.
    pub pending: Option<PromptQuestion>,
    /// The message to show along with `pending`.
    pub notice: Option<String>,
}

impl ReplayPrompter {
    pub fn new(answers: Vec<PromptAnswer>) -> Self {
        Self {
            answers: answers.into(),
            pending: None,
            notice: None,
        }
    }

    /// Take the next recorded answer, or record `question` as pending.
    fn next(&mut self, question: PromptQuestion) -> Result<PromptAnswer> {
        match self.answers.pop_front() {
            Some(answer) => {
                // Any notice was about a question that has since been answered
                self.notice = None;
                Ok(answer)
            }
            None => {
                self.pending = Some(question);
                bail!("more input is needed")
            }
        }
    }
}

impl Prompter for ReplayPrompter {
    fn input(&mut self, prompt: &str, default: Option<&str>, allow_empty: bool) -> Result<String> {
        match self.next(PromptQuestion::Input {
            prompt: prompt.to_string(),
            default: default.map(str::to_string),
            allow_empty,
        })? {
            PromptAnswer::Text(text) => Ok(text),
            other => bail!("expected text for '{prompt}', got {other:?}"),
        }
    }

    fn password(&mut self, prompt: &str, confirm: bool) -> Result<String> {
        match self.next(PromptQuestion::Password {
            prompt: prompt.to_string(),
            confirm,
        })? {
            PromptAnswer::Text(text) => Ok(text),
            other => bail!("expected text for '{prompt}', got {other:?}"),
        }
    }

    fn confirm(&mut self, prompt: &str, default: bool) -> Result<bool> {
        match self.next(PromptQuestion::Confirm {
            prompt: prompt.to_string(),
            default,
        })? {
            PromptAnswer::Bool(value) => Ok(value),
            other => bail!("expected yes/no for '{prompt}', got {other:?}"),
        }
    }

    fn select(&mut self, prompt: &str, items: &[String], default: usize) -> Result<usize> {
        match self.next(PromptQuestion::Select {
            prompt: prompt.to_string(),
            items: items.to_vec(),
            default,
        })? {
            PromptAnswer::Index(index) if index < items.len() => Ok(index),
            other => bail!("expected a choice for '{prompt}', got {other:?}"),
        }
    }

    fn notify(&mut self, message: &str) {
        self.notice = Some(message.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::options::{hostname::Hostname, minimum_size::MinimumSize, ntp::Ntp};

    #[test]
    fn replays_answers_then_reports_the_next_question() {
        let mut hostname = Hostname::default();
        let mut ntp = Ntp::default();

        let mut prompter = ReplayPrompter::new(vec![PromptAnswer::Text("web-01".into())]);
        hostname.prompt(&mut prompter).unwrap();
        assert_eq!(hostname.0, "web-01");

        // The second prompt has no answer left
        assert!(ntp.prompt(&mut prompter).is_err());
        assert!(matches!(
            prompter.pending,
            Some(PromptQuestion::Confirm { default: true, .. })
        ));
    }

    #[test]
    fn rejected_answers_produce_a_notice() {
        let mut size = MinimumSize::default();

        let mut prompter = ReplayPrompter::new(vec![PromptAnswer::Text("bogus".into())]);
        assert!(size.prompt(&mut prompter).is_err());
        assert!(matches!(
            prompter.pending,
            Some(PromptQuestion::Input { .. })
        ));
        assert!(prompter.notice.is_some());

        // A valid retry clears the notice and completes the prompt
        let mut prompter = ReplayPrompter::new(vec![
            PromptAnswer::Text("bogus".into()),
            PromptAnswer::Text("32G".into()),
        ]);
        size.prompt(&mut prompter).unwrap();
        assert!(prompter.pending.is_none());
        assert!(prompter.notice.is_none());
    }

    #[test]
    fn mismatched_answer_types_are_errors() {
        let mut ntp = Ntp::default();
        let mut prompter = ReplayPrompter::new(vec![PromptAnswer::Text("yes".into())]);
        assert!(ntp.prompt(&mut prompter).is_err());
        assert!(prompter.pending.is_none());
    }
}
