mod cli;
#[cfg(windows)]
mod windows;

fn main() {
    cli::run("rsgui-decision");
}
