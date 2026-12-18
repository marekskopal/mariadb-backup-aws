//! Everything `mariadb-dump` is given: its arguments, the option file that carries the
//! connection settings and credentials, and validation of user-supplied dump options.
//!
//! The option file is fed to the child on stdin (`--defaults-extra-file=/dev/stdin`),
//! so the password never reaches the command line or the filesystem (spec §6.2).

use std::fmt::Write as _;
use std::path::PathBuf;

use secrecy::{ExposeSecret, SecretString};

/// Path the option file is read from: the child's stdin, which the pipeline connects to a
/// pipe holding the content of [`option_file`].
pub const OPTION_FILE_PATH: &str = "/dev/stdin";

/// Options every dump gets (spec §4.2): a consistent, non-locking `InnoDB` snapshot that
/// includes routines, events and triggers, with binary data and the character set kept
/// intact.
pub const DEFAULT_OPTIONS: [&str; 6] = [
    "--single-transaction",
    "--routines",
    "--events",
    "--triggers",
    "--hex-blob",
    "--default-character-set=utf8mb4",
];

/// Boolean `mariadb-dump` options a user may add through `DB_DUMP_OPTIONS`.
///
/// This is an allowlist of exact names, not a denylist: MariaDB's option parser accepts
/// any unambiguous prefix (`--result=x` means `--result-file=x`), `_` in place of `-`,
/// and `--loose-`/`--skip-`/`--enable-`/`--disable-`/`--maximum-` variants, so a list of
/// forbidden names could always be bypassed. Deliberately absent: options that redirect
/// output or change its format (`--result-file`, `--tab`, `--xml`, `--log-error`),
/// change how positional arguments are read (`--tables`), load other option files or
/// plugins (`--defaults-*`, `--plugin-dir`, `--default-auth`), override connection
/// settings, or keep going after an error (`--force`).
const ALLOWED_FLAGS: &[&str] = &[
    "add-drop-database",
    "add-drop-table",
    "add-drop-trigger",
    "add-locks",
    "allow-keywords",
    "apply-slave-statements",
    "comments",
    "compact",
    "complete-insert",
    "compress",
    "create-options",
    "delayed-insert",
    "disable-keys",
    "dump-date",
    "events",
    "extended-insert",
    "flush-logs",
    "flush-privileges",
    "gtid",
    "hex-blob",
    "include-master-host-port",
    "insert-ignore",
    "lock-all-tables",
    "lock-tables",
    "no-autocommit",
    "no-create-db",
    "no-create-info",
    "no-data",
    "no-tablespaces",
    "opt",
    "order-by-primary",
    "quick",
    "quote-names",
    "replace",
    "routines",
    "set-charset",
    "single-transaction",
    "skip-add-drop-table",
    "skip-add-locks",
    "skip-comments",
    "skip-create-options",
    "skip-disable-keys",
    "skip-dump-date",
    "skip-events",
    "skip-extended-insert",
    "skip-lock-tables",
    "skip-opt",
    "skip-quick",
    "skip-quote-names",
    "skip-routines",
    "skip-set-charset",
    "skip-triggers",
    "skip-tz-utc",
    "triggers",
    "tz-utc",
];

/// `mariadb-dump` options that take a value, allowed only as `--name=value`. The joined
/// form is required so a value can never be mistaken for a further option.
const ALLOWED_VALUED: &[&str] = &[
    "default-character-set",
    "dump-slave",
    "ignore-database",
    "ignore-table",
    "ignore-table-data",
    "master-data",
    "max-allowed-packet",
    "max-statement-time",
    "net-buffer-length",
    "where",
];

/// A validated extra `mariadb-dump` option, normalised to `--name` or `--name=value`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DumpOption(String);

impl DumpOption {
    /// The option as passed to `mariadb-dump`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Parses and validates `DB_DUMP_OPTIONS`: shell-word splitting (quotes honoured, no
/// shell involved), then every token checked against the allowlist.
pub fn parse_dump_options(value: &str) -> Result<Vec<DumpOption>, String> {
    split_shell_words(value)?
        .iter()
        .map(|token| validate_dump_option(token))
        .collect()
}

fn validate_dump_option(token: &str) -> Result<DumpOption, String> {
    let rejected = |why: &str| format!("dump option `{token}` is not allowed: {why}");

    let Some(body) = token.strip_prefix("--") else {
        return Err(rejected(
            "use the long form `--name` or `--name=value`; short options are not accepted",
        ));
    };
    let (name, value) = match body.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (body, None),
    };
    let name = name.replace('_', "-");

    if ALLOWED_FLAGS.contains(&name.as_str()) {
        return match value {
            None => Ok(DumpOption(format!("--{name}"))),
            Some(_) => Err(rejected("this option takes no value")),
        };
    }
    if ALLOWED_VALUED.contains(&name.as_str()) {
        return match value {
            Some(value) if !value.is_empty() => Ok(DumpOption(format!("--{name}={value}"))),
            _ => Err(rejected(
                "this option needs a value, written as `--name=value`",
            )),
        };
    }

    Err(rejected(
        "it is not on the allowlist (it could redirect the output, load other files, \
         change the connection, or is not a known mariadb-dump option)",
    ))
}

/// Splits a string into words the way a POSIX shell would, without running one:
/// whitespace separates words, `'…'` is literal, `"…"` honours `\"`, `\\`, `\$` and
/// `` \` ``, and a backslash outside quotes escapes the next character.
pub fn split_shell_words(value: &str) -> Result<Vec<String>, String> {
    #[derive(PartialEq)]
    enum State {
        Between,
        Word,
        Single,
        Double,
    }

    let mut words = Vec::new();
    let mut word = String::new();
    let mut state = State::Between;
    let mut chars = value.chars();

    while let Some(c) = chars.next() {
        match state {
            State::Between | State::Word => match c {
                c if c.is_whitespace() => {
                    if state == State::Word {
                        words.push(std::mem::take(&mut word));
                        state = State::Between;
                    }
                }
                '\'' => state = State::Single,
                '"' => state = State::Double,
                '\\' => {
                    word.push(
                        chars
                            .next()
                            .ok_or("dump options end with a lone backslash")?,
                    );
                    state = State::Word;
                }
                c => {
                    word.push(c);
                    state = State::Word;
                }
            },
            State::Single => match c {
                '\'' => state = State::Word,
                c => word.push(c),
            },
            State::Double => match c {
                '"' => state = State::Word,
                '\\' => {
                    let next = chars
                        .next()
                        .ok_or("dump options have an unterminated double quote")?;
                    if !matches!(next, '"' | '\\' | '$' | '`') {
                        word.push('\\');
                    }
                    word.push(next);
                }
                c => word.push(c),
            },
        }
    }

    match state {
        State::Single => Err("dump options have an unterminated single quote".to_owned()),
        State::Double => Err("dump options have an unterminated double quote".to_owned()),
        State::Word => {
            words.push(word);
            Ok(words)
        }
        State::Between => Ok(words),
    }
}

/// Which databases to dump.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Databases {
    /// `--all-databases`.
    All,
    /// `--databases -- a b c` (always with `--databases`, so the dump contains the
    /// `CREATE DATABASE` and `USE` statements needed to restore it).
    List(Vec<String>),
}

/// Parses the comma-separated `DB_DATABASES` value. Empty means all databases.
pub fn parse_databases(value: &str) -> Result<Databases, String> {
    let names: Vec<String> = value
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    if names.is_empty() {
        return Ok(Databases::All);
    }

    for (index, name) in names.iter().enumerate() {
        if name.chars().count() > 64 {
            return Err(format!(
                "database name `{name}` is longer than 64 characters"
            ));
        }
        if name.starts_with('-') {
            return Err(format!("database name `{name}` must not start with `-`"));
        }
        if name.chars().any(char::is_control) {
            return Err(format!(
                "database name `{}` contains a control character",
                name.escape_debug()
            ));
        }
        if names.iter().take(index).any(|earlier| earlier == name) {
            return Err(format!("database `{name}` is listed twice"));
        }
    }

    Ok(Databases::List(names))
}

/// Builds the `mariadb-dump` argument list (without the program name). Connection
/// settings and credentials are not here: they are in the option file.
#[must_use]
pub fn dump_args(extra: &[DumpOption], databases: &Databases) -> Vec<String> {
    let mut args = vec![format!("--defaults-extra-file={OPTION_FILE_PATH}")];
    args.extend(DEFAULT_OPTIONS.iter().map(|&option| option.to_owned()));
    args.extend(extra.iter().map(|option| option.as_str().to_owned()));

    match databases {
        Databases::All => args.push("--all-databases".to_owned()),
        Databases::List(names) => {
            args.push("--databases".to_owned());
            // End of options: nothing after this can be read as an option, even if a
            // name slipped past validation.
            args.push("--".to_owned());
            args.extend(names.iter().cloned());
        }
    }

    args
}

/// Arguments for a connectivity check (`config check`): `mariadb-dump` logs in, checks
/// TLS and walks the selected databases, but writes no schema or data.
#[must_use]
pub fn check_args(databases: &Databases) -> Vec<String> {
    let mut args: Vec<String> = [
        format!("--defaults-extra-file={OPTION_FILE_PATH}").as_str(),
        "--no-data",
        "--no-create-info",
        "--no-create-db",
        "--skip-routines",
        "--skip-events",
        "--skip-triggers",
        "--skip-comments",
    ]
    .iter()
    .map(|&arg| arg.to_owned())
    .collect();
    match databases {
        Databases::All => args.push("--all-databases".to_owned()),
        Databases::List(names) => {
            args.push("--databases".to_owned());
            args.push("--".to_owned());
            args.extend(names.iter().cloned());
        }
    }
    args
}

/// Where `mariadb-dump` connects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// TCP host and port.
    Tcp { host: String, port: u16 },
    /// Local Unix socket.
    Socket(PathBuf),
}

/// TLS policy for the database connection (spec §6.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tls {
    /// Encrypted and the server certificate verified, against `ca` or, without one, the
    /// client's defaults. MariaDB ≥ 11.4 also verifies its auto-generated certificate
    /// through the password, so this works without a CA file on Docker networks.
    Verify { ca: Option<PathBuf> },
    /// Encrypted, certificate not verified.
    Required,
    /// Unencrypted.
    Disabled,
}

/// Everything the option file carries. Only options every client in the `[client]`
/// group understands may go here: `mariadb-dump` exits on an unknown one (it has no
/// `connect-timeout`, for example, which is why there is no connect timeout setting;
/// `BACKUP_TIMEOUT` bounds a hanging connection).
pub struct ConnectionSettings<'a> {
    pub endpoint: &'a Endpoint,
    pub user: &'a str,
    pub password: &'a SecretString,
    pub tls: &'a Tls,
}

/// Renders the `[client]` option file. Every string value is quoted (see [`quote`]).
/// Fails if a value contains a NUL byte, which an option file cannot carry.
pub fn option_file(settings: &ConnectionSettings<'_>) -> Result<SecretString, String> {
    let mut file = String::from("[client]\n");
    let line = |file: &mut String, key: &str, value: &str| -> Result<(), String> {
        let quoted = quote(value).ok_or_else(|| format!("database {key} contains a NUL byte"))?;
        // Writing to a String cannot fail.
        let _ = writeln!(file, "{key}={quoted}");
        Ok(())
    };

    line(&mut file, "user", settings.user)?;
    line(&mut file, "password", settings.password.expose_secret())?;
    match settings.endpoint {
        Endpoint::Tcp { host, port } => {
            line(&mut file, "host", host)?;
            let _ = writeln!(file, "port={port}");
        }
        Endpoint::Socket(path) => {
            let path = path
                .to_str()
                .ok_or_else(|| "database socket path is not valid UTF-8".to_owned())?;
            line(&mut file, "socket", path)?;
        }
    }
    match settings.tls {
        Tls::Verify { ca } => {
            file.push_str("ssl\nssl-verify-server-cert\n");
            if let Some(ca) = ca {
                let ca = ca
                    .to_str()
                    .ok_or_else(|| "database TLS CA path is not valid UTF-8".to_owned())?;
                line(&mut file, "ssl-ca", ca)?;
            }
        }
        Tls::Required => file.push_str("ssl\nskip-ssl-verify-server-cert\n"),
        Tls::Disabled => file.push_str("skip-ssl\n"),
    }

    Ok(SecretString::from(file))
}

/// Quotes a value for a MariaDB option file: wrapped in double quotes, with `\`, `"`,
/// newline and carriage return escaped. Unquoted, the client would cut the value at `#`
/// and trim surrounding spaces. Verified against MariaDB 11.8 for passwords containing
/// `"`, `\`, `'`, `#`, `;`, `=`, `$()`, backticks, tabs, newlines, leading and trailing
/// spaces and non-ASCII text. Returns `None` for a value containing NUL.
#[must_use]
pub fn quote(value: &str) -> Option<String> {
    let mut quoted = String::with_capacity(value.len().saturating_add(2));
    quoted.push('"');
    for c in value.chars() {
        match c {
            '\0' => return None,
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            c => quoted.push(c),
        }
    }
    quoted.push('"');

    Some(quoted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(value: &str) -> Result<Vec<String>, String> {
        parse_dump_options(value).map(|options| options.into_iter().map(|o| o.0).collect())
    }

    #[test]
    fn shell_words() {
        assert_eq!(split_shell_words("").unwrap(), Vec::<String>::new());
        assert_eq!(split_shell_words("  a  b\tc ").unwrap(), ["a", "b", "c"]);
        assert_eq!(
            split_shell_words(r#"--where="id > 5""#).unwrap(),
            ["--where=id > 5"]
        );
        assert_eq!(split_shell_words("'a b'c").unwrap(), ["a bc"]);
        assert_eq!(split_shell_words(r#""a\"b\\c\d""#).unwrap(), [r#"a"b\c\d"#]);
        assert_eq!(split_shell_words(r"a\ b").unwrap(), ["a b"]);
        assert_eq!(split_shell_words("''").unwrap(), [""]);
        assert!(split_shell_words("'open").is_err());
        assert!(split_shell_words("\"open").is_err());
        assert!(split_shell_words("trailing\\").is_err());
    }

    #[test]
    fn allowed_options_are_normalised() {
        assert_eq!(
            options("--skip_lock_tables --ignore-table=app.sessions --where='id > 5'").unwrap(),
            [
                "--skip-lock-tables",
                "--ignore-table=app.sessions",
                "--where=id > 5"
            ],
        );
    }

    #[test]
    fn options_that_bypass_a_denylist_are_rejected() {
        for bad in [
            "--result-file=/tmp/x",
            "--result=/tmp/x",        // prefix abbreviation of --result-file
            "--result_file=/tmp/x",   // underscore spelling
            "--loose-result-file=/x", // loose- prefix
            "-r/tmp/x",
            "-T/tmp",
            "--tab=/tmp",
            "--defaults-file=/etc/x",
            "--defaults-extra-file=/x",
            "--plugin-dir=/tmp",
            "--default-auth=evil",
            "--password=x",
            "--user=root",
            "--host=evil",
            "--port=1",
            "--socket=/x",
            "--skip-ssl",
            "--ssl-verify-server-cert",
            "--tables",
            "--xml",
            "--force",
            "--log-error=/tmp/x",
            "app",
            "--",
        ] {
            assert!(options(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn option_shape_is_checked() {
        assert!(options("--quick=1").is_err(), "flag with a value");
        assert!(
            options("--ignore-table").is_err(),
            "valued option without a value"
        );
        assert!(options("--ignore-table=").is_err(), "empty value");
        assert!(
            options("--ignore-table app.t").is_err(),
            "separate value word"
        );
    }

    #[test]
    fn databases() {
        assert_eq!(parse_databases("").unwrap(), Databases::All);
        assert_eq!(parse_databases(" , ").unwrap(), Databases::All);
        assert_eq!(
            parse_databases("app, reporting ,logs").unwrap(),
            Databases::List(vec!["app".into(), "reporting".into(), "logs".into()]),
        );
        assert!(parse_databases("--result-file=/x").is_err());
        assert!(parse_databases("app,app").is_err());
        assert!(parse_databases(&"x".repeat(65)).is_err());
        assert!(parse_databases("a\nb").is_err());
    }

    #[test]
    fn args() {
        let extra = parse_dump_options("--skip-lock-tables").unwrap();
        assert_eq!(
            dump_args(&extra, &Databases::List(vec!["app".into(), "logs".into()])),
            [
                "--defaults-extra-file=/dev/stdin",
                "--single-transaction",
                "--routines",
                "--events",
                "--triggers",
                "--hex-blob",
                "--default-character-set=utf8mb4",
                "--skip-lock-tables",
                "--databases",
                "--",
                "app",
                "logs",
            ],
        );
        assert_eq!(
            dump_args(&[], &Databases::All).last().unwrap(),
            "--all-databases"
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(quote("plain").unwrap(), r#""plain""#);
        assert_eq!(quote("p\"a\\s#s ").unwrap(), r#""p\"a\\s#s ""#);
        assert_eq!(quote("a\nb\rc").unwrap(), r#""a\nb\rc""#);
        assert_eq!(quote("tab\there").unwrap(), "\"tab\there\"");
        assert_eq!(quote("a\0b"), None);
    }

    #[test]
    fn option_file_content() {
        let password = SecretString::from("p\"w#d ");
        let tcp = Endpoint::Tcp {
            host: "db".into(),
            port: 3307,
        };
        let settings = |tls| ConnectionSettings {
            endpoint: &tcp,
            user: "backup",
            password: &password,
            tls,
        };

        let verify = Tls::Verify {
            ca: Some("/etc/ca.pem".into()),
        };
        assert_eq!(
            option_file(&settings(&verify)).unwrap().expose_secret(),
            "[client]\nuser=\"backup\"\npassword=\"p\\\"w#d \"\nhost=\"db\"\nport=3307\n\
             ssl\nssl-verify-server-cert\nssl-ca=\"/etc/ca.pem\"\n",
        );
        assert!(
            option_file(&settings(&Tls::Required))
                .unwrap()
                .expose_secret()
                .ends_with("ssl\nskip-ssl-verify-server-cert\n")
        );
        assert!(
            option_file(&settings(&Tls::Disabled))
                .unwrap()
                .expose_secret()
                .ends_with("skip-ssl\n")
        );

        let socket = Endpoint::Socket("/run/mysqld/mysqld.sock".into());
        let content = option_file(&ConnectionSettings {
            endpoint: &socket,
            ..settings(&Tls::Disabled)
        })
        .unwrap();
        assert!(
            content
                .expose_secret()
                .contains("socket=\"/run/mysqld/mysqld.sock\"\n")
        );
        assert!(!content.expose_secret().contains("host="));

        let nul = SecretString::from("a\0b");
        assert!(
            option_file(&ConnectionSettings {
                password: &nul,
                ..settings(&Tls::Disabled)
            })
            .is_err()
        );
    }
}
