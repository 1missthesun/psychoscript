//! Executes `return 1` through `psychoscript_blood::Runtime` and prints `1`: one program through the
//! Rust embedder over the Blood library's C11 ABI, for the cold-start benchmark column.

fn main() {
    let runtime = psychoscript_blood::Runtime::new();
    let outcome = runtime.execute("return 1");
    match outcome.result {
        Ok(value) => println!("{value}"),
        Err(diagnostic) => {
            eprintln!("{diagnostic}");
            std::process::exit(1);
        }
    }
}
