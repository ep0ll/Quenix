class Quenix < Formula
  desc "Sandboxed Nix expression evaluator decoupled from the Nix daemon over gRPC"
  homepage "https://github.com/ep0ll/Quenix"
  license "MIT"
  head "https://github.com/ep0ll/Quenix.git", branch: "main", submodules: true

  depends_on "rust" => :build

  def install
    system "cargo", "build", "--release", "--locked", "--bin", "quenixd", "--bin", "quenix-eval"
    bin.install "target/release/quenixd"
    bin.install "target/release/quenix-eval"
  end

  service do
    run [opt_bin/"quenixd", "--listen-unix", var/"run/quenixd.sock"]
    keep_alive true
    working_dir var
    log_path var/"log/quenixd.log"
    error_log_path var/"log/quenixd.log"
  end

  test do
    assert_match "quenix-eval", shell_output("#{bin}/quenix-eval --help")
    assert_match "quenixd", shell_output("#{bin}/quenixd --help")
  end
end
