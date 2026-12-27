//! Compiles `proto/config.proto` into the descriptor set that the crate embeds. protox is a Rust protobuf compiler,
//! so the build needs no `protoc` binary.

use std::path::PathBuf;

use protox::Compiler;

fn main() {
  println!("cargo:rerun-if-changed=proto");
  let mut compiler = Compiler::new(["proto"]).expect("the proto directory is readable");
  compiler.include_imports(true);
  compiler.open_file("config.proto").unwrap_or_else(|error| panic!("{error:?}"));
  let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
  std::fs::write(out.join("config.bin"), compiler.encode_file_descriptor_set())
    .expect("write the descriptor set");
}
