fn main() {
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=ui/icons/oryva.ico");
        winresource::WindowsResource::new()
            .set_icon("ui/icons/oryva.ico")
            .set("ProductName", "Oryva Native")
            .set("FileDescription", "Oryva Native")
            .compile()
            .expect("embed Oryva Windows resources");
    }
    // Worktrees have their own HEAD but usually share the branch refs.
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git").args(args).output().ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    println!("cargo:rerun-if-env-changed=ORYVA_BUILD_REVISION");
    if let Ok(revision) = std::env::var("ORYVA_BUILD_REVISION") {
        println!("cargo:rustc-env=ORYVA_REVISION={revision}");
    } else if let Some(revision) = git(&["describe", "--always", "--dirty", "--abbrev=12"]) {
        println!("cargo:rustc-env=ORYVA_REVISION={revision}");
        for name in [
            Some("HEAD".to_string()),
            git(&["symbolic-ref", "-q", "HEAD"]),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(path) = git(&["rev-parse", "--git-path", &name]) {
                println!("cargo:rerun-if-changed={path}");
            }
        }
    }
    slint_build::compile("ui/app.slint").expect("Slint build failed");
}
