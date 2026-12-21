fn main() -> std::process::ExitCode {
    leadhand::cli::main(std::env::args_os().collect())
}
