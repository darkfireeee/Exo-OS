#[cfg(target_os = "exo")]
exo_coreutils::exo_command!(exo_coreutils::bare::cmd_uname);
#[cfg(not(target_os = "exo"))]
fn main() { println!("{}", std::env::consts::OS); }
