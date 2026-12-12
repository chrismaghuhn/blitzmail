fn main() {
    // `sqlx::migrate!` embeds the SQL files at compile time but cannot tell
    // cargo to watch them, so rebuild whenever a migration changes.
    println!("cargo:rerun-if-changed=migrations");
}
