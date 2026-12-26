#[cfg(target_os = "exo")]
exo_coreutils::exo_command!(exo_coreutils::bare::cmd_dirname);
#[cfg(not(target_os = "exo"))]
fn main() {}
