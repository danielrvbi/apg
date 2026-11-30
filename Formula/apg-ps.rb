# PowerShell scanner frontend for apg. Builds the psfrontend binary and drops it
# into the shared frontends dir the `scanner` formula's bin/apg wrapper points
# at. Requires a current stable Rust toolchain, crates.io (tree-sitter =0.26.13,
# woodruffw-trough-tree-sitter-powershell =0.1.6, the one crate exporting
# tree_sitter_powershell) and a C compiler at build time: it compiles the
# tree-sitter runtime and the woodruffw-trough grammar's generated C sources.
# Scanning itself has NO scan-time dependency: the parser is statically linked
# and the frontend never shells out.

class ApgPs < Formula
  desc "PowerShell scanner frontend for apg"
  homepage "https://github.com/antz29/apg"
  url "https://github.com/antz29/apg.git",
      tag:      "v0.32.0",
      revision: "e5f7527c42c454a8357a1787c8d81b8edc073369"
  license "MIT"
  head "https://github.com/antz29/apg.git", branch: "main"

  bottle do
    root_url "https://github.com/antz29/apg/releases/download/v0.32.0"
    rebuild 9
    sha256 cellar: :any_skip_relocation, arm64_sequoia: "5a2bd1fa6bed43f0d814163b46a76ce60dfc3f48a6e0bc2dbfb8e22f34179a8c"
  end

  # A bottle block is merged here by the bottle workflow once this formula is
  # registered there and a tagged release publishes a bottle.

  depends_on "rust" => :build
  depends_on "scanner"

  def install
    cd "src/pslib" do
      system "cargo", "build", "--release", "--bin", "psfrontend"
    end
    (share/"apg/frontends").install "src/pslib/target/release/psfrontend"
  end

  test do
    assert_path_exists share/"apg/frontends/psfrontend"
  end
end
