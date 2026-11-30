use std::path::PathBuf;

use airdrop_workspace::demo::Server;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "Usage: airdrop-demo DIRECTORY [LISTEN_IP:PORT]";
    let mut args = std::env::args_os().skip(1);
    let directory = args.next().ok_or(USAGE)?;
    if directory == "--help" && args.len() == 0 {
        println!("{USAGE}");
        return Ok(());
    }
    let address = match args.next() {
        Some(value) => value.to_str().ok_or(USAGE)?.parse()?,
        None => "127.0.0.1:6010".parse()?,
    };
    if args.len() != 0 {
        return Err(USAGE.into());
    }
    let server = Server::bind(&PathBuf::from(directory), address, None).await?;
    println!("Open {}{}", server.origin, server.path);
    server
        .serve(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
