//! The release a build belongs to (`lf_core::bugs::VERSION`, `COMMIT`) comes from the environment.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=LF_RELEASE_VERSION");
    println!("cargo:rerun-if-env-changed=LF_GIT_COMMIT");
}
