//! leanfastd: the server with the engines "stock" and "pipe" (see `leanfastd::cli`).

fn main() {
    leanfastd::cli::run(&|_| None)
}
