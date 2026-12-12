mod cli;
#[cfg(windows)]
mod windows;

fn main() {
    cli::run("autogui-control");
}
