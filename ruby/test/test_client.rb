# frozen_string_literal: true

require_relative "test_helper"
require "digest"
require "json"
require "pathname"
require "socket"

class ClientTest < WebsnapTest
  def test_round_trip
    ws = client
    app(path("src"))
    p = ws.pack(Pathname(path("src")), name: "v1")
    assert p[:snapshot].start_with?("b3:")
    assert_equal 3, p[:files]
    again = ws.pack(path("src"))
    assert_equal p[:snapshot], again[:snapshot], "packing is not deterministic"
    assert_equal 0, again[:new_blobs]

    info = ws.inspect_snapshot("v1", files: true)
    assert_equal p[:snapshot], info[:descriptor][:snapshot]
    refute_empty info[:entries]
    v = ws.verify("v1")
    assert_equal "passed", v[:integrity]
    assert_equal "unsigned", v[:authenticity]

    r = ws.restore(p[:snapshot], path("out"))
    assert_equal 3, r[:report][:files]
    assert_equal 'console.log("app")', File.read(path("out", "assets", "app.js"))
    # A value that starts with "-" stays a value.
    Dir.chdir(path) { ws.restore(p[:snapshot], "-out") }
    assert File.file?(path("-out", "index.html"))

    ws.tag("v1-copy", "v1")
    assert_equal 2, ws.history[:refs].size
    assert_match(/\A\d+\.\d+\.\d+/, ws.version)
  end

  def test_errors
    ws = client
    e = assert_raises(Websnap::NotFoundError) { ws.inspect_snapshot("missing") }
    assert_equal "not_found", e.kind
    assert_equal 4, e.exit_code
    refute e.transient?
    # Values that look like flags stay values.
    assert_raises(Websnap::NotFoundError) { ws.inspect_snapshot("--help") }
    assert_raises(ArgumentError) { ws.pack(path("src"), nmae: "typo") }
    missing = Websnap::Client.new(binary: path("absent"))
    assert_raises(Websnap::LaunchError) { missing.history }
    assert_raises(Websnap::LaunchError) { missing.version }
  end

  def test_signatures
    ws = client
    app(path("src"))
    key = path("release.key")
    k = ws.generate_key(key)
    assert k[:public_key].start_with?("ed25519:")
    assert_equal k[:public_key], ws.public_key(key)[:public_key]
    assert_raises(Websnap::IoError) { ws.generate_key(key) }

    p = ws.pack(path("src"), signing_key: key)
    v = ws.verify(p[:snapshot], trusted_keys: [k[:public_key]], require_signature: true)
    assert_equal k[:public_key], v[:authenticity].dig(:trusted, :key)

    other = ws.generate_key(path("other.key"))
    assert_raises(Websnap::AuthenticationError) do
      ws.restore(p[:snapshot], path("out"), trusted_keys: [other[:public_key]], require_signature: true)
    end
    refute File.exist?(path("out")), "a refused restore wrote output"
  end

  def test_bundles
    ws = client
    app(path("src"))
    a = ws.pack(path("src"))
    app(path("src"), "\n// v2")
    b = ws.pack(path("src"))
    d = ws.diff(a[:snapshot], b[:snapshot])
    assert_equal ["modified"], d[:changes].map { |c| c[:change] }

    full = ws.export(a[:snapshot], path("a.snap"))
    delta = ws.export(b[:snapshot], path("b.snap.delta"), bases: [a[:snapshot]])
    assert_operator delta[:bytes], :<, full[:bytes]
    refute delta[:complete]

    other = Websnap::Client.new(binary: ws.binary, store: path("other"), no_fsync: true)
    other.import(path("a.snap"))
    assert_equal b[:snapshot], other.import(path("b.snap.delta"))[:snapshot]
  end

  def test_push_and_rollback
    ws = client
    site = path("site")
    assert_nil ws.current(site)
    app(path("src"))
    a = ws.pack(path("src"))
    first = ws.push(a[:snapshot], site, activate: true)
    assert first[:activated]
    assert_nil first[:previous]

    app(path("src"), "\n// v2")
    b = ws.pack(path("src"))
    second = ws.push(b[:snapshot], site, activate: true)
    assert_operator second[:payload_bytes], :<=, 1000
    assert_equal a[:snapshot], second[:previous]

    rb = ws.rollback(site)
    assert_equal a[:snapshot], rb[:snapshot]
    refute rb[:materialized]
    cur = ws.current(site)
    assert_equal a[:snapshot], cur[:snapshot]
    assert_equal b[:snapshot], cur[:previous]
    assert File.file?(File.join(cur[:dir], "index.html"))
    ws.rollback(site, b[:snapshot][0, 12], keep_releases: 2)

    # A failing after hook with on_failure = "rollback" raises HookError and
    # leaves the release that was current active.
    hooks = path("hooks.toml")
    File.write(hooks, %([[after_activate]]\ncommand = ["false"]\non_failure = "rollback"\n))
    e = assert_raises(Websnap::HookError) { ws.rollback(site, hooks: hooks) }
    assert_equal 9, e.exit_code
    assert_includes e.message, "rolled back to #{b[:snapshot]}"
  end

  def test_progress_and_cancel
    skip "cancellation on Windows ends the process instead of interrupting it" if Gem.win_platform?
    src = path("src")
    FileUtils.mkdir_p(src)
    20_000.times { |i| File.binwrite(File.join(src, "f#{i}"), SecureRandom.random_bytes(2000)) }

    cancel = Websnap::Cancellation.new
    ws = client(progress: ->(_) { cancel.cancel })
    started = Process.clock_gettime(Process::CLOCK_MONOTONIC)
    assert_raises(Websnap::CancelledError) { ws.pack(src, name: "v1", cancel: cancel) }
    assert_operator Process.clock_gettime(Process::CLOCK_MONOTONIC) - started, :<, 30
    ws.progress = nil
    assert_empty ws.history[:refs], "a cancelled pack published a reference"

    phases = Queue.new
    ws.progress = ->(p) { phases << p[:phase] }
    ws.pack(src)
    assert_includes Array.new(phases.size) { phases.pop }, "pack"

    assert_raises(Websnap::CancelledError) { ws.pack(src, name: "v2", timeout: 0.01) }
  end

  # Runs against an S3-compatible endpoint given in WEBSNAP_TEST_S3_ENDPOINT
  # with a bucket named "releases" (such as moto's server, which CI starts).
  def test_bucket
    endpoint = ENV.fetch("WEBSNAP_TEST_S3_ENDPOINT", "")
    skip "WEBSNAP_TEST_S3_ENDPOINT is not set" if endpoint.empty?
    ws = client(env: { AWS_ACCESS_KEY_ID: "test", AWS_SECRET_ACCESS_KEY: "test", AWS_REGION: "us-east-1",
                       AWS_ENDPOINT_URL: endpoint })
    bucket = "s3://releases/rb-#{SecureRandom.hex(6)}"
    app(path("src"))
    k = ws.generate_key(path("release.key"))
    trust = { trusted_keys: [k[:public_key]], require_signature: true, allow_http: true }
    a = ws.pack(path("src"), name: "production", signing_key: path("release.key"))
    ws.push("production", bucket, allow_http: true)

    plan = ws.sync(bucket, "production", root: path("srv"), dry_run: true, **trust)
    assert plan[:changed]
    assert plan[:dry_run]
    assert_equal a[:snapshot], plan[:snapshot]
    first = ws.sync(bucket, "production", root: path("srv"), **trust)
    assert first[:changed]
    assert_operator first[:fetched][:artifact_bytes], :>=, 300_000

    # follow picks up the next release.
    stop = Websnap::Cancellation.new
    changes = Queue.new
    follower = Thread.new do
      ws.follow(bucket, "production", root: path("srv"), every: 0.2, cancel: stop, **trust) { |r| changes << r }
    end
    app(path("src"), "\n// v2")
    b = ws.pack(path("src"), name: "production", signing_key: path("release.key"))
    ws.push("production", bucket, allow_http: true)
    deadline = Process.clock_gettime(Process::CLOCK_MONOTONIC) + 30
    sleep 0.05 while changes.empty? && Process.clock_gettime(Process::CLOCK_MONOTONIC) < deadline
    refute changes.empty?, "follow did not pick up the new release"
    r = changes.pop
    assert_equal b[:snapshot], r[:snapshot]
    assert_operator r[:fetched][:payload_bytes], :<=, 1000
    assert_equal a[:snapshot], r[:activated][:previous]
    stop.cancel
    assert follower.join(30), "follow did not stop"
  end

  def test_deploy
    server, uploads = netlify_mock
    url = "http://127.0.0.1:#{server.addr[1]}"
    ws = client(env: { "WEBSNAP_NETLIFY_API_URL" => url, "NETLIFY_AUTH_TOKEN" => "rb-token" })
    app(path("src"))
    a = ws.pack(path("src"))
    first = ws.deploy(a[:snapshot], "netlify://site1", allow_http: true)
    assert_equal "netlify", first[:platform]
    assert_equal "https://site1.netlify.app", first[:url]
    assert_equal first[:files], first[:uploaded_files]

    app(path("src"), "\n// v2")
    b = ws.pack(path("src"))
    second = ws.deploy(b[:snapshot], "netlify://site1", allow_http: true, preview: true, branch: "main")
    assert_equal 1, second[:uploaded_files]
    assert second[:preview]
    assert_equal first[:files] + 1, uploads.call

    assert_raises(Websnap::InvalidInputError) { ws.deploy(a[:snapshot], path("dir")) }
    ws.env = { "WEBSNAP_NETLIFY_API_URL" => url, "NETLIFY_AUTH_TOKEN" => "wrong" }
    e = assert_raises(Websnap::AuthenticationError) { ws.deploy(a[:snapshot], "netlify://site1", allow_http: true) }
    refute_includes e.message, "wrong"
  ensure
    server&.close
  end

  def test_release_threshold
    ws = client
    app(path("src"))
    keys = %w[a.key b.key].map { |k| path(k) }
    pubs = keys.map { |k| ws.generate_key(k)[:public_key] }
    bucket = "file://#{"/" unless path("bucket").start_with?("/")}#{path("bucket").tr("\\", "/")}"
    ws.pack(path("src"), name: "stable")
    trust = { trusted_keys: pubs, threshold: 2, max_age: 3600, state_dir: path("state") }
    reader = Websnap::Client.new(binary: ws.binary, store: path("reader"), no_fsync: true)

    ws.push("stable", bucket, signing_key: keys[0])
    assert_raises(Websnap::AuthenticationError) { reader.pull(bucket, "stable", **trust) }
    ws.push("stable", bucket, signing_key: keys)
    reader.pull(bucket, "stable", **trust)
  end

  FLEET = <<~TOML
    [fleet]
    name = "web"

    [distribution]
    root = "/srv/app"
    retries = 0

    [[nodes]]
    name = "node-1"
    address = "127.0.0.1:8418"

    [[nodes]]
    name = "node-2"
    address = "127.0.0.1:8419"
  TOML

  def test_distribute
    # No host is reachable: an SSH program that does not exist, on any platform.
    seen = []
    ws = client(env: { "WEBSNAP_SSH" => "websnap-test-no-such-ssh" }, progress: ->(p) { seen << p })
    app(path("src"))
    p = ws.pack(path("src"))
    File.write(path("fleet.toml"), FLEET)
    bucket = "file://#{"/" unless path("bucket").start_with?("/")}#{path("bucket").tr("\\", "/")}"

    # Nodes that fail still give a report, not an error.
    r = ws.distribute(p[:snapshot], fleet: path("fleet.toml"), origin: bucket, direct: true)
    assert_equal [p[:snapshot], "web", false, 2, 2], r.values_at(:snapshot, :fleet, :mesh, :nodes, :failed)
    assert_equal %w[node-1 node-2], r[:node_results].map { |n| n[:name] }.sort
    # Nodes, not bytes; both count once they are out of attempts.
    assert_equal({ phase: "distribute", done: 2, total: 2 }, seen.select { |p| p[:phase] == "distribute" }.last)
    assert(r[:node_results].all? { |n| !n[:ok] && n[:role] == "direct" && n[:error].is_a?(String) })
    # The snapshot was published to the bucket first.
    assert File.exist?(path("bucket", "snapshots", "#{p[:snapshot][3..]}.snap.json"))
    # Errors before any node is tried are errors.
    assert_raises(Websnap::InvalidInputError) { ws.distribute(p[:snapshot], fleet: path("fleet.toml")) }
  end

  private

  # Stands in for Netlify's deploy API: digests in, missing digests out,
  # uploads by path, then a ready deploy. One request per connection.
  def netlify_mock
    server = TCPServer.new("127.0.0.1", 0)
    held = {}
    required = []
    uploads = 0
    lock = Mutex.new
    Thread.new do
      loop do
        conn = server.accept
        Thread.new(conn) do |c|
          method, target = c.gets.to_s.split
          headers = {}
          while (line = c.gets) && line != "\r\n"
            name, value = line.split(":", 2)
            headers[name.downcase] = value.strip
          end
          body = c.read(headers["content-length"].to_i).to_s
          status, reply = lock.synchronize do
            if headers["authorization"] != "Bearer rb-token"
              [401, { message: "unauthorized" }]
            elsif method == "POST" && target == "/sites/site1/deploys"
              required = JSON.parse(body)["files"].values.uniq.reject { |s| held[s] }
              [200, { id: "d1", state: "prepared", required: required }]
            elsif method == "PUT" && target.start_with?("/deploys/d1/files/")
              held[Digest::SHA1.hexdigest(body)] = true
              uploads += 1
              [200, {}]
            elsif method == "GET" && target == "/sites/site1/deploys/d1"
              state = required.all? { |s| held[s] } ? "ready" : "prepared"
              [200, { id: "d1", state: state, ssl_url: "https://site1.netlify.app" }]
            else
              [404, { message: "not found" }]
            end
          end
          out = JSON.generate(reply)
          c.write("HTTP/1.1 #{status} X\r\nContent-Type: application/json\r\nContent-Length: #{out.bytesize}\r\n" \
                  "Connection: close\r\n\r\n#{out}")
        rescue IOError, SystemCallError
          nil
        ensure
          c.close
        end
      end
    rescue IOError, SystemCallError
      nil
    end
    [server, -> { lock.synchronize { uploads } }]
  end
end
