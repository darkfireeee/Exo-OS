#[cfg(target_os = "exo")]
exo_coreutils::exo_command!(exo_coreutils::bare::cmd_whoami);
#[cfg(not(target_os = "exo"))]
fn main() { println!("{}", std::env::var("USER").unwrap_or_else(|_| "user".into())); }
