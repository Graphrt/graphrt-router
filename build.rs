//! Puts the commit the binary was built from inside the binary, so an image can be checked against the commit
//! it is labelled with (graphrt-billing infra/scripts/verify-image.sh). The image build passes it as
//! GRAPHRT_GIT_SHA (Dockerfile ARG GIT_SHA); a local build says `unknown`.

fn main() {
    println!("cargo:rerun-if-env-changed=GRAPHRT_GIT_SHA");
    let sha = std::env::var("GRAPHRT_GIT_SHA")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s.len() <= 40 && s.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=GRAPHRT_BUILD_SHA={sha}");
    // One literal in the binary that a script can grep for: graphrt-build-sha=<sha>;
    println!("cargo:rustc-env=GRAPHRT_BUILD_MARKER=graphrt-build-sha={sha};");
}
