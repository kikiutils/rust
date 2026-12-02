#![cfg(feature = "env")]

use std::{
    env,
    num::ParseIntError,
    process::Command,
};

use kikiutils::env::{
    required,
    required_parse,
};

#[test]
fn required_values_and_parse_errors() -> anyhow::Result<()> {
    const NUMBER: &str = "KIKIUTILS_ENV_TEST_NUMBER";
    const SPACED: &str = "KIKIUTILS_ENV_TEST_SPACED";
    const EMPTY: &str = "KIKIUTILS_ENV_TEST_EMPTY";
    const MISSING: &str = "KIKIUTILS_ENV_TEST_MISSING";
    #[cfg(any(unix, windows))]
    const NON_UNICODE: &str = "KIKIUTILS_ENV_TEST_NON_UNICODE";
    const CHILD: &str = "KIKIUTILS_ENV_TEST_CHILD";

    if env::var_os(CHILD).is_some() {
        assert_eq!(required_parse::<u16>(NUMBER)?, u16::MAX);
        assert_eq!(required(SPACED)?, " 42 ");
        let error = required_parse::<u16>(SPACED).unwrap_err();
        assert_eq!(error.to_string(), format!("invalid {SPACED}:  42 "));
        assert_eq!(
            error.downcast_ref::<ParseIntError>().map(ParseIntError::kind),
            Some(&std::num::IntErrorKind::InvalidDigit)
        );
        for (key, reason) in [
            (EMPTY, "is empty"),
            (MISSING, "is not set"),
            #[cfg(any(unix, windows))]
            (NON_UNICODE, "is not valid Unicode"),
        ] {
            assert_eq!(required(key).unwrap_err().to_string(), format!("{key} {reason}"));
        }
        return Ok(());
    }

    let mut child = Command::new(env::current_exe()?);
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        child.env(NON_UNICODE, std::ffi::OsStr::from_bytes(&[0xff]));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        child.env(NON_UNICODE, std::ffi::OsString::from_wide(&[0xd800]));
    }
    let output = child
        .args(["--exact", "required_values_and_parse_errors"])
        .env(CHILD, "1")
        .env(NUMBER, "65535")
        .env(SPACED, " 42 ")
        .env(EMPTY, "")
        .env_remove(MISSING)
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
    Ok(())
}
