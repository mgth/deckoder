//! Runs the tests of the SolidCraft bridge, which is in Python: a fake
//! SolidCraft on one side, a fake daemon on the other.

use std::path::Path;
use std::process::Command;

#[test]
fn the_solidcraft_bridge_passes_its_tests() {
    // The tests read TOML with the standard library: Python 3.11.
    let recent = Command::new("python3")
        .args(["-I", "-c", "import tomllib"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !recent {
        eprintln!("python3 absent ou antérieur à 3.11 : test sauté");
        return;
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../bridges/solidcraft/test_deckoder_solidcraft.py");
    let out = Command::new("python3")
        .args(["-I", "-B"])
        .arg(script)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
