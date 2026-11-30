use std::{
    env::{
        self,
        VarError,
    },
    error::Error,
    str::FromStr,
};

use anyhow::{
    Context,
    bail,
};

pub fn required(name: &str) -> anyhow::Result<String> {
    match env::var(name) {
        Ok(value) if value.is_empty() => bail!("{name} is empty"),
        Ok(value) => Ok(value),
        Err(VarError::NotPresent) => bail!("{name} is not set"),
        Err(VarError::NotUnicode(_)) => bail!("{name} is not valid Unicode"),
    }
}

/// Parse errors include the variable's value in their context.
pub fn required_parse<T>(name: &str) -> anyhow::Result<T>
where
    T: FromStr,
    T::Err: Error + Send + Sync + 'static,
{
    let value = required(name)?;
    value.parse().with_context(|| format!("invalid {name}: {value}"))
}
