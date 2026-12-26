#[cfg(target_os = "exo")]
exo_coreutils::exo_command!(exo_coreutils::bare::cmd_clear);
#[cfg(not(target_os = "exo"))]
fn main() { print!("\x1b[2J\x1b[H"); }
