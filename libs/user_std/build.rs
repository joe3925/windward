#[path = "abi/bindings.rs"]
mod bindings;

use std::env;
use std::path::Path;

fn main() {
    let host = env::var_os("CARGO_CFG_LEEWARD").is_none()
        && env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("leeward");
    bindings::generate(Path::new("dll/src"), host);
}
