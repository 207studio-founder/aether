use std::io::IsTerminal;

pub struct Ui {
    pub color: bool,
}

impl Ui {
    pub fn detect() -> Self {
        let no_color = std::env::var_os("NO_COLOR").is_some();
        let tty = std::io::stderr().is_terminal() || std::io::stdout().is_terminal();
        Self {
            color: tty && !no_color,
        }
    }

    pub fn ok_badge(&self) -> &'static str {
        if self.color {
            "\x1b[32m[OK]\x1b[0m"
        } else {
            "[OK]"
        }
    }

    pub fn warn_badge(&self) -> &'static str {
        if self.color {
            "\x1b[33m[WARN]\x1b[0m"
        } else {
            "[WARN]"
        }
    }

    pub fn fail_badge(&self) -> &'static str {
        if self.color {
            "\x1b[31m[FAIL]\x1b[0m"
        } else {
            "[FAIL]"
        }
    }

    pub fn print_banner(&self, version: &str, provider: &str, model: &str) {
        if self.color {
            eprintln!(
                "\x1b[1;36mAETHER\x1b[0m v{version} \x1b[2m|\x1b[0m \x1b[33m{provider}\x1b[0m \x1b[2m/\x1b[0m {model}"
            );
        } else {
            eprintln!("AETHER v{version} | {provider} / {model}");
        }
    }

    pub fn print_tool_start(&self, name: &str, id: &str) {
        if self.color {
            eprintln!("\n\x1b[36m->\x1b[0m \x1b[1m{name}\x1b[0m \x1b[2m({id})\x1b[0m");
        } else {
            eprintln!("\n[tool start {name} {id}]");
        }
    }

    pub fn print_tool_end(&self, name: &str, is_error: bool) {
        if is_error {
            if self.color {
                eprintln!("\x1b[31m[err]\x1b[0m {name}");
            } else {
                eprintln!("[tool end {name} err=true]");
            }
        } else if self.color {
            eprintln!("\x1b[32m[ok]\x1b[0m {name}");
        } else {
            eprintln!("[tool end {name} err=false]");
        }
    }

    pub fn print_meter(&self, meter_line: &str) {
        if self.color {
            eprintln!("\n\x1b[2m{meter_line}\x1b[0m");
        } else {
            eprintln!("\n{meter_line}");
        }
    }

    pub fn print_error(&self, msg: &str) {
        if self.color {
            eprintln!("\n\x1b[1;31m[error]\x1b[0m {msg}");
        } else {
            eprintln!("\n[error] {msg}");
        }
    }
}
