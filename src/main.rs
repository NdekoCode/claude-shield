use std::process::ExitCode;

fn exit_code(code: i32) -> ExitCode {
    let byte = u8::try_from(code).unwrap_or(1);
    ExitCode::from(byte)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os().skip(1).map(|arg| arg.to_string_lossy().into_owned()).collect();
    let is_hook = args.first().is_some_and(|command| command == "hook");
    if is_hook {
        let code = shield::hook::main(&args[1..]);
        return ExitCode::from(code);
    }
    let code = shield::cli::main(&args);
    exit_code(code)
}
