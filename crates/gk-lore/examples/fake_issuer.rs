//! The test login provider as a program, for `scripts/run-e2e-lore.sh`:
//! `fake_issuer <port> <polls before a login is approved>`. Prints the part
//! of the Lore server's configuration that names it, then serves until killed.

#[path = "../tests/issuer/mod.rs"]
mod issuer;

fn main() {
    let mut args = std::env::args().skip(1).map(|a| a.parse::<u32>());
    let (Some(Ok(port)), Some(Ok(pending))) = (args.next(), args.next()) else {
        eprintln!("usage: fake_issuer <port> <polls before approval>");
        std::process::exit(2);
    };
    let s = issuer::Issuer::start(port as u16, pending);
    println!("{}", s.server_config());
    loop {
        std::thread::park();
    }
}
