use crate::builder::prompt::{Prompt, Prompter};
use anyhow::Result;
use serde::{Deserialize, Serialize};

/// A list of packages to install.
#[derive(Clone, Serialize, Deserialize, Debug, Default)]
pub struct Packages(pub Vec<String>);

impl Prompt for Packages {
    fn prompt(&mut self, prompter: &mut dyn Prompter) -> Result<()> {
        loop {
            let pkg = prompter.input("Package to install (leave blank to finish)", None, true)?;

            if pkg.is_empty() {
                break;
            }

            self.0.push(pkg);

            if !prompter.confirm("Add another package?", true)? {
                break;
            }
        }

        Ok(())
    }
}
