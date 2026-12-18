//! Process hardening (spec §6.5), applied before any command runs.

/// Files this process creates are private to its user, and it cannot dump core: a core
/// file would contain the database password and, during `restore`, the private key.
pub fn apply() {
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));

    let no_core = rustix::process::Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    if let Err(error) = rustix::process::setrlimit(rustix::process::Resource::Core, no_core) {
        eprintln!("warning: cannot disable core dumps: {error}");
    }
    #[cfg(target_os = "linux")]
    if let Err(error) =
        rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
    {
        // Also stops other processes of the same user from attaching with ptrace.
        eprintln!("warning: cannot mark the process non-dumpable: {error}");
    }
}

/// Backups run as an unprivileged user; root needs `ALLOW_ROOT=true`.
pub fn refuse_root(allow_root: bool) -> Result<(), String> {
    if rustix::process::geteuid().as_raw() == 0 && !allow_root {
        return Err(
            "refusing to run as root; run as an unprivileged user (the image uses UID 65532) \
             or set ALLOW_ROOT=true"
                .to_owned(),
        );
    }
    Ok(())
}
