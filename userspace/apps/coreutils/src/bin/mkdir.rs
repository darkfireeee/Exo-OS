#[cfg(target_os = "exo")]
exo_coreutils::exo_command!(exo_coreutils::bare::cmd_mkdir);

#[cfg(not(target_os = "exo"))]
fn main() {
    std::process::exit(exo_coreutils::host::host_main("mkdir"));
}
