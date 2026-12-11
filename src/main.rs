mod cli;
#[cfg(windows)]
mod ui;

/// 根据参数启动搜索窗口、后台进程或命令行动作。
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    match args.first().map(String::as_str) {
        None | Some("--config" | "--socket") => return ui::run(&args),
        Some("gui") => return ui::run(&args[1..]),
        #[cfg(debug_assertions)]
        Some("--visual-fixture-light" | "--visual-fixture-dark") => return ui::run(&args),
        Some("--index-worker") => return ui::run_worker(args.get(1).map(String::as_str)),
        _ => {}
    }
    match cli::run(&args) {
        Ok(out) => println!("{out}"),
        Err(error) => {
            eprintln!("{}", error.to_json());
            std::process::exit(error.exit_code());
        }
    }
}
