//! The scripted model provider of the tests as a program, for tests that run
//! Octipus as a whole (`rust/scripts/web-live.sh`).
//!
//! `fake_provider <address:port> <script.json>`: serves until it is killed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/common/fake_provider.rs"]
mod fake_provider;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [address, script] = args.as_slice() else {
        eprintln!("usage: fake_provider <address:port> <script.json>");
        std::process::exit(2);
    };
    let script = std::fs::read_to_string(script).expect("read the script");
    let script = serde_json::from_str(&script).expect("the script is JSON");
    let server = fake_provider::FakeProvider::start_on(address, script).await;
    println!("{}", server.url);
    std::future::pending::<()>().await;
}
