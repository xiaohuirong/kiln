mod admission;
pub(crate) mod client;
mod config;
mod controller;
mod storage;
mod store;
mod vm;
mod worker;

use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    config: PathBuf,
}

pub fn controller_main() -> Result<()> {
    controller::run(&Args::parse().config)
}

pub fn worker_main() -> Result<()> {
    worker::run(&Args::parse().config)
}
