//! Pure command builders for the cross-platform OS credential-store backends.
//!
//! These helpers are compiled on every platform so their argument/script
//! shapes can be unit-tested deterministically without touching a real
//! credential store. The live backends ([`crate::windows_credential`] and
//! [`crate::linux_secret_service`]) only execute the results.
//!
//! * Windows: PowerShell + WinRT `Windows.Security.Credentials.PasswordVault`.
//!   Parameters are passed via environment variables so secret values never
//!   appear on the command line (visible to process listings) and need no
//!   quoting/escaping.
//! * Linux: `secret-tool` (libsecret CLI) with attributes
//!   `service=<key> account=umr`. The write path feeds the password on stdin.

/// Environment variables carrying the parameters for the PowerShell script.
pub const ENV_SERVICE: &str = "UMR_CRED_SERVICE";
/// Account name used for stored generic credentials.
pub const ENV_ACCOUNT: &str = "UMR_CRED_ACCOUNT";
/// Secret value passed to the PowerShell write script.
pub const ENV_PASSWORD: &str = "UMR_CRED_PASSWORD";

/// PowerShell script for a given operation (`read` / `write` / `delete`).
pub fn windows_powershell_script(op: &str) -> Option<&'static str> {
    match op {
        "read" => Some(
            r#"$ErrorActionPreference = 'Stop'
[Windows.Security.Credentials.PasswordVault, Windows.Security.Credentials, ContentType = WindowsRuntime] | Out-Null
$vault = New-Object Windows.Security.Credentials.PasswordVault
$cred = $vault.Retrieve($env:UMR_CRED_SERVICE, $env:UMR_CRED_ACCOUNT)
$cred.RetrievePassword()
[Console]::Out.Write($cred.Password)"#,
        ),
        "write" => Some(
            r#"$ErrorActionPreference = 'Stop'
[Windows.Security.Credentials.PasswordVault, Windows.Security.Credentials, ContentType = WindowsRuntime] | Out-Null
$vault = New-Object Windows.Security.Credentials.PasswordVault
try { $old = $vault.Retrieve($env:UMR_CRED_SERVICE, $env:UMR_CRED_ACCOUNT); $vault.Remove($old) } catch {}
$cred = New-Object Windows.Security.Credentials.PasswordCredential($env:UMR_CRED_SERVICE, $env:UMR_CRED_ACCOUNT, $env:UMR_CRED_PASSWORD)
$vault.Add($cred)"#,
        ),
        "delete" => Some(
            r#"$ErrorActionPreference = 'Stop'
[Windows.Security.Credentials.PasswordVault, Windows.Security.Credentials, ContentType = WindowsRuntime] | Out-Null
$vault = New-Object Windows.Security.Credentials.PasswordVault
$cred = $vault.Retrieve($env:UMR_CRED_SERVICE, $env:UMR_CRED_ACCOUNT)
$vault.Remove($cred)"#,
        ),
        _ => None,
    }
}

/// Full `powershell` argv for `op` (the program name itself is omitted).
pub fn windows_powershell_args(op: &str) -> Option<Vec<String>> {
    let script = windows_powershell_script(op)?;
    Some(vec![
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-Command".to_string(),
        script.to_string(),
    ])
}

/// Environment key/value pairs for the PowerShell script.
pub fn windows_powershell_env(
    service: &str,
    account: &str,
    password: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = vec![
        (ENV_SERVICE.to_string(), service.to_string()),
        (ENV_ACCOUNT.to_string(), account.to_string()),
    ];
    if let Some(password) = password {
        env.push((ENV_PASSWORD.to_string(), password.to_string()));
    }
    env
}

/// `secret-tool` argv for `op` (the program name itself is omitted).
///
/// * `read` → `["lookup", "service", <service>, "account", <account>]`
/// * `write` → `["store", "--label=umr", "service", <service>, "account", <account>]`
///   (the password is piped on stdin, never passed as an argument)
/// * `delete` → `["clear", "service", <service>, "account", <account>]`
pub fn linux_secret_tool_args(op: &str, service: &str, account: &str) -> Option<Vec<String>> {
    let s = |v: &str| v.to_string();
    match op {
        "read" => Some(vec![
            s("lookup"),
            s("service"),
            s(service),
            s("account"),
            s(account),
        ]),
        "write" => Some(vec![
            s("store"),
            s("--label=umr"),
            s("service"),
            s(service),
            s("account"),
            s(account),
        ]),
        "delete" => Some(vec![
            s("clear"),
            s("service"),
            s(service),
            s("account"),
            s(account),
        ]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_scripts_cover_all_ops_and_unknown_is_none() {
        for op in ["read", "write", "delete"] {
            let args = windows_powershell_args(op).expect("args");
            assert_eq!(args[0], "-NoProfile");
            assert_eq!(args[1], "-NonInteractive");
            assert_eq!(args[2], "-Command");
            assert!(args[3].contains("PasswordVault"));
        }
        assert!(windows_powershell_args("bogus").is_none());
        assert!(windows_powershell_script("write")
            .unwrap()
            .contains("PasswordCredential"));
        assert!(windows_powershell_script("read")
            .unwrap()
            .contains("RetrievePassword"));
        assert!(windows_powershell_script("delete")
            .unwrap()
            .contains("$vault.Remove"));
        // The write script must read the secret from the environment, never argv.
        let args = windows_powershell_args("write").unwrap();
        assert!(args.iter().all(|a| a != "UMR_CRED_PASSWORD"));
        assert!(windows_powershell_script("write")
            .unwrap()
            .contains("$env:UMR_CRED_PASSWORD"));
    }

    #[test]
    fn windows_env_carries_service_account_and_optional_password() {
        let env = windows_powershell_env("openrouter", "umr", Some("sk-secret"));
        assert!(env.contains(&(ENV_SERVICE.to_string(), "openrouter".to_string())));
        assert!(env.contains(&(ENV_ACCOUNT.to_string(), "umr".to_string())));
        assert!(env.contains(&(ENV_PASSWORD.to_string(), "sk-secret".to_string())));
        let read_env = windows_powershell_env("openrouter", "umr", None);
        assert!(read_env.iter().all(|(k, _)| k != ENV_PASSWORD));
    }

    #[test]
    fn linux_secret_tool_arguments_match_ops() {
        assert_eq!(
            linux_secret_tool_args("read", "openrouter", "umr").unwrap(),
            vec!["lookup", "service", "openrouter", "account", "umr"]
        );
        assert_eq!(
            linux_secret_tool_args("write", "openrouter", "umr").unwrap(),
            vec![
                "store",
                "--label=umr",
                "service",
                "openrouter",
                "account",
                "umr"
            ]
        );
        assert_eq!(
            linux_secret_tool_args("delete", "openrouter", "umr").unwrap(),
            vec!["clear", "service", "openrouter", "account", "umr"]
        );
        assert!(linux_secret_tool_args("bogus", "s", "a").is_none());
    }
}
