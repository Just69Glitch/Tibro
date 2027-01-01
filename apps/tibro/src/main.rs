#![cfg_attr(
    all(
        feature = "native-player",
        target_os = "windows",
        not(debug_assertions)
    ),
    windows_subsystem = "windows"
)]

#[cfg(feature = "native-player")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    player_app::run_native_player()
}

#[cfg(not(feature = "native-player"))]
fn main() {
    println!("Tibro, built without the player");
    println!("Build with --features native-player for the player.");
    println!("See README.md for build instructions.");
}
