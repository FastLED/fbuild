// aux-build:fbuild_build.rs
// aux-build:fbuild_deploy.rs
// FastLED/fbuild#2539: the CLI naming the build and deploy crates. The lint matches
// on the originating crate's name, so same-named stubs are enough.
extern crate fbuild_build;
extern crate fbuild_deploy;

fn plan(_: fbuild_build::Plan) {}

fn main() {
    let _ = plan;
    fbuild_deploy::deploy();
}
