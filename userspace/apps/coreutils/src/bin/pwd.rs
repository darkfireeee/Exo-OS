#[cfg(target_os = "exo")]
exo_coreutils::exo_command!(exo_coreutils::bare::cmd_pwd);
#[cfg(not(target_os = "exo"))]
fn main() { println!("{}", std::env::current_dir().unwrap().display()); }
