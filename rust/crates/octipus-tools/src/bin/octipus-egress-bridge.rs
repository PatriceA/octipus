//! The egress bridge launcher as its own executable, for the integration
//! tests (`CARGO_BIN_EXE_octipus-egress-bridge`). Production runs the same
//! code as `octipus __egress-bridge` ([`octipus_tools::shell::bridge`]).

#[tokio::main(flavor = "current_thread")]
async fn main() {
    use octipus_tools::shell::bridge::{BRIDGE_ARG, run};
    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.first().is_some_and(|a| a == BRIDGE_ARG) {
        args.remove(0);
    }
    std::process::exit(run(args).await);
}
