use anyhow::Result;

use crate::profile;
use crate::store;

pub fn run(alias: &str) -> Result<()> {
    let alias = store::validate_alias(alias)?;
    profile::delete_profile(alias)?;
    println!("removed profile '{}'", alias);
    Ok(())
}
