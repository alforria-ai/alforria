use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    alforria::cmd::debug::mark_startup();
    let mut ui = alforria::ui::Ui::production();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let code = alforria::run(&mut ui, &args);
    // The TUI and the one-shot commands run the server in this process:
    // what its sessions left in the background ends with it.
    alforria_core::process_group::kill_all();
    ExitCode::from(code as u8)
}
