//! Command-line flags: `--qr`, `--phone` and `-h`/`--help`.

/// Program name used in usage and error lines.
pub(crate) const PROG: &str = "telegram-mcp-login";

/// Login method chosen on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    /// Ask interactively.
    Ask,
    /// `--qr`.
    Qr,
    /// `--phone`.
    Phone,
}

/// What the command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Command {
    /// Run the login with this method.
    Run(Method),
    /// `-h` / `--help`: print this text and exit with status 0.
    Help(String),
    /// Bad arguments: print this text to stderr and exit with status 2.
    Usage(String),
}

fn usage_line() -> String {
    format!("usage: {PROG} [-h] [--qr | --phone]")
}

/// The `--help` text.
pub(crate) fn help_text() -> String {
    format!(
        "{}\n\n\
         Generate a Telegram session string for telegram-mcp.\n\n\
         options:\n  \
         -h, --help  show this help message and exit\n  \
         --qr        Use Telegram QR login without prompting for a login method.\n  \
         --phone     Use phone number + verification code login without prompting\n              \
         for a login method.\n",
        usage_line()
    )
}

fn usage_error(message: &str) -> Command {
    Command::Usage(format!("{}\n{PROG}: error: {message}\n", usage_line()))
}

/// Parses the arguments after the program name.
pub(crate) fn parse<I, S>(args: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut method = Method::Ask;
    let mut unknown: Vec<String> = Vec::new();
    for arg in args {
        let arg = arg.as_ref();
        let (wanted, name) = match arg {
            "-h" | "--help" => return Command::Help(help_text()),
            "--qr" => (Method::Qr, "--qr"),
            "--phone" => (Method::Phone, "--phone"),
            other => {
                unknown.push(other.to_owned());
                continue;
            }
        };
        match method {
            Method::Ask => method = wanted,
            current if current == wanted => {}
            current => {
                let other = if current == Method::Qr {
                    "--qr"
                } else {
                    "--phone"
                };
                return usage_error(&format!(
                    "argument {name}: not allowed with argument {other}"
                ));
            }
        }
    }
    if !unknown.is_empty() {
        return usage_error(&format!("unrecognized arguments: {}", unknown.join(" ")));
    }
    Command::Run(method)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic)]

    use super::*;

    #[test]
    fn flags() {
        assert_eq!(parse::<_, &str>([]), Command::Run(Method::Ask));
        assert_eq!(parse(["--qr"]), Command::Run(Method::Qr));
        assert_eq!(parse(["--phone"]), Command::Run(Method::Phone));
        assert_eq!(parse(["--qr", "--qr"]), Command::Run(Method::Qr));
    }

    #[test]
    fn help() {
        let Command::Help(text) = parse(["--phone", "-h"]) else {
            panic!("expected help");
        };
        assert!(text.starts_with("usage: telegram-mcp-login [-h] [--qr | --phone]\n"));
        assert!(text.contains("--qr        Use Telegram QR login"));
        assert_eq!(parse(["--help"]), Command::Help(help_text()));
    }

    #[test]
    fn errors() {
        assert_eq!(
            parse(["--qr", "--phone"]),
            Command::Usage(
                "usage: telegram-mcp-login [-h] [--qr | --phone]\n\
                 telegram-mcp-login: error: argument --phone: not allowed with argument --qr\n"
                    .into()
            )
        );
        assert_eq!(
            parse(["--phone", "x", "--y"]),
            Command::Usage(
                "usage: telegram-mcp-login [-h] [--qr | --phone]\n\
                 telegram-mcp-login: error: unrecognized arguments: x --y\n"
                    .into()
            )
        );
    }
}
