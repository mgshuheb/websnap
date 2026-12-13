# frozen_string_literal: true

require "minitest/autorun"
require "securerandom"
require "fileutils"
require "tmpdir"
require "websnap"

class WebsnapTest < Minitest::Test
  EXE = Gem.win_platform? ? "websnap.exe" : "websnap"

  # WEBSNAP_BIN, the repository's release build, or websnap on PATH.
  def self.binary
    @binary ||= ENV["WEBSNAP_BIN"].to_s.then do |bin|
      next bin unless bin.empty?

      built = File.expand_path("../../target/release/#{EXE}", __dir__)
      next built if File.file?(built)

      ENV["PATH"].to_s.split(File::PATH_SEPARATOR).map { |d| File.join(d, EXE) }.find { |p| File.executable?(p) }
    end
  end

  def setup
    skip "websnap binary not found; set WEBSNAP_BIN or build with cargo build --release -p websnap-cli" unless self.class.binary
    @dir = Dir.mktmpdir("websnap-rb")
  end

  def teardown
    FileUtils.rm_rf(@dir) if @dir
  end

  def client(**opts)
    Websnap::Client.new(binary: self.class.binary, store: path("store"), no_fsync: true, **opts)
  end

  def path(*parts)
    File.join(@dir, *parts)
  end

  # A small app: an entry page, a script and 300 kB of random data.
  def app(dir, extra = "")
    FileUtils.mkdir_p(File.join(dir, "assets"))
    File.write(File.join(dir, "index.html"), '<script src="assets/app.js"></script>')
    File.write(File.join(dir, "assets", "app.js"), %(console.log("app")#{extra}))
    big = File.join(dir, "assets", "big.bin")
    File.binwrite(big, SecureRandom.random_bytes(300_000)) unless File.exist?(big)
  end
end
