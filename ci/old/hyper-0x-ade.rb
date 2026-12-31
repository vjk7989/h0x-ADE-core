class Hyper0xAde < Formula
  desc "Terminals and coding agents that keep running"
  homepage "https://app.hyper0x.org"
  version "0.1.56"
  license "Apache-2.0"

  on_macos do
    depends_on arch: :arm64

    on_arm do
      url "https://github.com/hyper-0x/h0x-ADE-Releases/releases/download/v#{version}/h0x-ade-macos-aarch64.tar.gz"
      sha256 "f1695ba106f96cf071d0cadef8408322609e38d78df872a79e0b1de071c05436"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/hyper-0x/h0x-ADE-Releases/releases/download/v#{version}/h0x-ade-linux-aarch64.tar.gz"
      sha256 "06c2c5dfc6b5de9ffac349b292b02840918e4bb17a040b826644c867304441b6"
    end
    on_intel do
      url "https://github.com/hyper-0x/h0x-ADE-Releases/releases/download/v#{version}/h0x-ade-linux-x86_64.tar.gz"
      sha256 "d6856cb420f163b21ea8995f381654bd21e56e80392a2a72a289889d145818dc"
    end
  end

  # Each archive holds one folder, and Homebrew starts inside it.
  def install
    if OS.mac?
      (libexec/"HyperOx.app").install Dir["*"]
      bin.install_symlink libexec/"HyperOx.app/Contents/MacOS/HyperOx" => "h0x-ade"
    else
      # The app updates itself only when this file is beside it; here brew does.
      rm "h0x-ade.svg"
      libexec.install Dir["*"]
      bin.install_symlink libexec/"h0x-ade"
    end
  end

  def caveats
    text = <<~EOS
      Start Hyper-0x ADE with: h0x-ade
      It needs h0x-core and offers to install it when it opens.
      brew uninstall leaves h0x-core, settings and sessions in place.
    EOS
    on_macos do
      text += <<~EOS
        This app is ad-hoc signed and not notarized by Apple.
        To have it in your Applications folder:
          ln -s "#{opt_libexec}/HyperOx.app" ~/Applications/HyperOx.app
      EOS
    end
    text
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/h0x-ade --version")
  end
end
