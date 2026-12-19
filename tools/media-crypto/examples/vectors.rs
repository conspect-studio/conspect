//! PUBLIC TEST ONLY. Run `cargo run --locked --example vectors` for synthetic interoperability JSON.
#[path = "vectors/generate.rs"]
mod generate;

fn main() {
    println!(
        "{}",
        serde_json::to_string_pretty(&generate::document()).expect("test JSON")
    );
}
