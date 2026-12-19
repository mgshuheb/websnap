# frozen_string_literal: true

require "json"
require "open3"

module Websnap
  # A token that cancels running calls. Pass it as +cancel:+ to any Client
  # method and call #cancel from another thread: the running command is
  # interrupted, stops at its next checkpoint and leaves stores, outputs and
  # release roots in their previous state, and the call raises CancelledError.
  class Cancellation
    def initialize
      @cancelled = false
    end

    def cancel
      @cancelled = true
    end

    def cancelled?
      @cancelled
    end
  end

  # Runs websnap commands. Every method runs the websnap binary with an
  # argument list (never a shell), parses its JSON output into a Hash with
  # symbol keys, and raises a Websnap::Error subclass on failure.
  #
  #   ws = Websnap::Client.new(store: "/var/cache/websnap")
  #   snap = ws.pack("dist", name: "web")
  #   ws.push("web", "ssh://deploy@host/srv/app", activate: true)
  #
  # Every method also takes +cancel:+ (a Cancellation) and +timeout:+
  # (seconds); an expired timeout cancels the call the same way.
  #
  # Settings are read on every call. A Client may be shared between threads
  # while its settings are not changed.
  class Client
    # The websnap executable. Default: "websnap" on PATH.
    attr_accessor :binary
    # The content store directory. Default: $WEBSNAP_STORE, then the
    # per-user cache directory.
    attr_accessor :store
    # Skip fsync. Faster, but a power loss may lose recent writes.
    attr_accessor :no_fsync
    # Added to the environment of each command, for example bucket
    # credentials such as AWS_ACCESS_KEY_ID. The process environment is
    # inherited too.
    attr_accessor :env
    # Called with a Hash (:phase, :done, :total) as long operations
    # progress, from a separate thread. :done and :total count logical
    # content bytes, except in the "distribute" phase, where they count the
    # fleet's nodes.
    attr_accessor :progress
    # Called with each of the command's other diagnostic lines, such as retry
    # warnings, from a separate thread.
    attr_accessor :log
    # Seconds a cancelled command may take to stop before it is killed.
    attr_accessor :cancel_grace

    def initialize(binary: "websnap", store: nil, no_fsync: false, env: {}, progress: nil, log: nil, cancel_grace: 10)
      @binary = binary
      @store = store
      @no_fsync = no_fsync
      @env = env
      @progress = progress
      @log = log
      @cancel_grace = cancel_grace
    end

    TRUST = %i[trusted_keys require_signature require_release allow_downgrade trust_root threshold max_age
               state_dir].freeze
    CALL = %i[cancel timeout].freeze
    private_constant :TRUST, :CALL

    # Creates a snapshot of +dir+ in the store.
    #
    # name:: point a reference at the new snapshot
    # exclude:, include:: globs; include overrides exclusions, the defaults
    #                     (.git, .env*, private keys, ...) included
    # default_excludes:: false turns the default exclusions off
    # signing_key:: a secret key file to sign the snapshot with
    # output:, descriptor:: also write a portable .snap bundle or the
    #                       .snap.json reference descriptor
    # runtime:: a Hash of informational runtime requirements recorded in
    #           the descriptor, such as { "ruby" => "3.3" }
    def pack(dir, **o)
      check(o, %i[name exclude include default_excludes signing_key output descriptor runtime])
      a = ["pack"]
      opt(a, "--name", o[:name])
      list(a, "--exclude", o[:exclude])
      list(a, "--include", o[:include])
      a << "--no-default-excludes" if o[:default_excludes] == false
      opt(a, "--sign", o[:signing_key])
      opt(a, "--output", o[:output])
      opt(a, "--descriptor", o[:descriptor])
      (o[:runtime] || {}).each { |k, v| a.push("--runtime=#{k}=#{v}") }
      run(a, [dir], **o)
    end

    # Describes a retained snapshot: a reference, an identity or a unique
    # identity prefix, or a .snap, .snap.delta or .snap.json file. With
    # +files: true+, every entry is listed.
    def inspect_snapshot(snapshot, files: false, **o)
      check(o, [])
      a = ["inspect"]
      a << "--files" if files
      run(a, [snapshot], **o)
    end

    # Re-hashes every object of a snapshot and applies the trust policy
    # (trusted_keys:, require_signature:, threshold:, trust_root:, ...).
    def verify(snapshot, **o)
      check(o, TRUST)
      run(["verify", *trust(o)], [snapshot], **o)
    end

    # Reconstructs a snapshot into +output+, atomically. +replace: true+
    # swaps an existing output directory. Takes the trust options.
    def restore(snapshot, output, replace: false, **o)
      check(o, TRUST)
      a = ["restore", "--output=#{path(output)}"]
      a << "--replace" if replace
      run(a + trust(o), [snapshot], **o)
    end

    # Compares two snapshots.
    def diff(old, new, **o)
      check(o, [])
      run(["diff"], [old, new], **o)
    end

    # Writes a portable .snap bundle, or with +bases:+ a .snap.delta without
    # the content of those snapshots.
    def export(snapshot, output, bases: [], **o)
      check(o, [])
      a = ["export", "--output=#{path(output)}"]
      list(a, "--base", bases)
      run(a, [snapshot], **o)
    end

    # Imports a .snap or .snap.delta bundle, verifying every object. Takes
    # the trust options.
    def import(file, **o)
      check(o, TRUST)
      run(["import", *trust(o)], [file], **o)
    end

    # Sends a snapshot to a release root (a directory or
    # ssh://[user@]host[:port]/path) or a bucket (s3://, gs://, azure://,
    # oci://, file://), transferring only missing content.
    #
    # activate:: make it the release root's current release, atomically
    # name:: the reference to set at the destination
    # signing_key:: a key file, or several, to sign a bucket reference's
    #               release statement with
    # expires:: seconds after which receivers refuse the release (buckets)
    # platforms:: e.g. ["linux-x86_64"] (buckets)
    # min_receiver:: oldest websnap version able to install it (buckets)
    # allow_http:: permit a plain http:// endpoint (local development)
    def push(snapshot, destination, **o)
      check(o, %i[activate name signing_key expires platforms min_receiver allow_http])
      a = ["push"]
      a << "--activate" if o[:activate]
      opt(a, "--name", o[:name])
      list(a, "--sign", Array(o[:signing_key]))
      opt(a, "--expires", seconds(o[:expires]))
      list(a, "--platform", o[:platforms])
      opt(a, "--min-receiver", o[:min_receiver])
      a << "--allow-http" if o[:allow_http]
      run(a, [snapshot, destination], **o)
    end

    # Publishes a snapshot to Netlify (netlify://SITE), Vercel
    # (vercel://[TEAM/]PROJECT) or Cloudflare Pages
    # (cloudflare-pages://ACCOUNT_ID/PROJECT), uploading only the files the
    # platform lacks, and waits for the deployment to go live. The token comes
    # from NETLIFY_AUTH_TOKEN, VERCEL_TOKEN or CLOUDFLARE_API_TOKEN; see #env.
    def deploy(snapshot, destination, preview: false, branch: nil, allow_http: false, **o)
      check(o, [])
      unless %w[netlify:// vercel:// cloudflare-pages://].any? { |s| destination.to_s.start_with?(s) }
        raise Websnap.error_for("invalid_input", "#{destination}: expected netlify://, vercel:// or cloudflare-pages://")
      end

      a = ["push"]
      a << "--preview" if preview
      opt(a, "--branch", branch)
      a << "--allow-http" if allow_http
      run(a, [snapshot, destination], **o)
    end

    # Fetches a snapshot into the store from a bucket (+snapshot+ names the
    # reference or identity), a descriptor URL, a published bundle URL or a
    # release root. Takes the trust options, +peers:+ (servers started with
    # websnap share; what they return is verified) and +allow_http:+.
    def pull(source, snapshot = nil, **o)
      check(o, TRUST + %i[peers allow_http])
      a = ["pull", *trust(o)]
      list(a, "--peer", o[:peers])
      a << "--allow-http" if o[:allow_http]
      run(a, [source, snapshot].compact, **o)
    end

    # Brings the release root +root+ to the snapshot a bucket reference (or
    # descriptor URL) names: fetches only missing objects, verifies them,
    # activates the snapshot atomically and collects content no kept release
    # needs. Does nothing when it is already current.
    #
    # Takes the trust options and peers:, keep_releases:, dry_run:, hooks:
    # (a hooks file; a failed hook raises HookError), retry_quarantined:,
    # allow_http:.
    def sync(source, snapshot, root:, **o)
      check(o, SYNC)
      run(["sync", "--root=#{path(root)}", *sync_args(o)], [source, snapshot].compact, **o)
    end

    # Updates every node of the fleet file +fleet+ to +snapshot+ from the
    # store, running websnap sync on each node over SSH, through the mesh
    # unless +direct:+. Returns the report also when nodes failed: check
    # :failed and :node_results.
    #
    # origin:: a bucket to publish the snapshot to and have nodes sync from;
    #          without it, this machine serves the snapshot as the fleet's
    #          [origin] node with +credentials:+ until every node is done
    # credentials:: this machine's mesh credentials directory (ca.pem,
    #               node.pem, node.key), as the [origin] node
    # listen:: address to serve on as the [origin] node (default: its
    #          address in the fleet file)
    # direct:: every node syncs from the source alone, without the mesh
    # parallel:: nodes updated at once (default: the fleet file's)
    # allow_http:: permit a plain http:// bucket (local development)
    def distribute(snapshot, fleet:, **o)
      check(o, %i[origin credentials listen direct parallel allow_http])
      a = ["distribute", "--fleet=#{path(fleet)}"]
      opt(a, "--origin", o[:origin])
      opt(a, "--credentials", o[:credentials])
      opt(a, "--listen", o[:listen])
      a << "--direct" if o[:direct]
      opt(a, "--parallel", o[:parallel])
      a << "--allow-http" if o[:allow_http]
      run(a, [snapshot], report: true, **o)
    end

    # Keeps +root+ at the snapshot the reference names, checking every
    # +every+ seconds, until +cancel+ is cancelled. Yields each result that
    # changed the release root. A failed check leaves the current release
    # serving, is passed to #log and is retried at the next interval.
    def follow(source, snapshot, root:, every:, cancel:, **o)
      check(o, SYNC - %i[dry_run])
      until cancel.cancelled?
        begin
          r = sync(source, snapshot, root: root, cancel: cancel, **o)
          yield r if r[:changed] && block_given?
        rescue CancelledError
          break
        rescue Error => e
          @log&.call(e.message)
        end
        deadline = now + every
        sleep([0.05, deadline - now].min) while now < deadline && !cancel.cancelled?
      end
      nil
    end

    # The active release of a local release root, or nil before the first
    # activation. :dir is the directory to load on every platform.
    def current(root, **o)
      check(o, [])
      run(["current", "--root=#{path(root)}"], [], **o)
    end

    # Makes a retained snapshot the current release of a local release root;
    # without +snapshot+, the previously active one.
    def rollback(root, snapshot = nil, keep_releases: nil, hooks: nil, **o)
      check(o, [])
      a = ["rollback", "--root=#{path(root)}"]
      opt(a, "--keep-releases", keep_releases)
      opt(a, "--hooks", hooks)
      run(a, [snapshot].compact, **o)
    end

    # Points the reference +name+ at a snapshot.
    def tag(name, snapshot, **o)
      check(o, [])
      run(["tag"], [name, snapshot], **o)
    end

    # Keeps a snapshot from garbage collection.
    def pin(snapshot, **o)
      check(o, [])
      run(["pin"], [snapshot], **o)
    end

    # Lets garbage collection consider a pinned snapshot again.
    def unpin(snapshot, **o)
      check(o, [])
      run(["unpin"], [snapshot], **o)
    end

    # Stops retaining a snapshot; garbage collection reclaims its content.
    def remove(snapshot, **o)
      check(o, [])
      run(["remove"], [snapshot], **o)
    end

    # Adds a signature by the secret key in +key+ to a snapshot.
    def sign(snapshot, key:, **o)
      check(o, [])
      run(["sign", "--key=#{path(key)}"], [snapshot], **o)
    end

    # The store's events and references.
    def history(**o)
      check(o, [])
      run(["history"], [], **o)
    end

    # Removes content no retained snapshot references. +keep_last:+ first
    # drops all but the N most recent unpinned, untagged snapshots; +wait:+
    # waits for running operations instead of raising ConflictError.
    def gc(dry_run: false, keep_last: nil, wait: false, **o)
      check(o, [])
      a = ["gc"]
      a << "--dry-run" if dry_run
      opt(a, "--keep-last", keep_last)
      a << "--wait" if wait
      run(a, [], **o)
    end

    # Writes a new Ed25519 secret key to +output+, readable only by its
    # owner. Never overwrites a file. Returns :public_key and :path.
    def generate_key(output, **o)
      check(o, [])
      run(["key", "generate", "--output=#{path(output)}"], [], **o)
    end

    # The public key ("ed25519:<hex>") of a secret key file.
    def public_key(key, **o)
      check(o, [])
      run(["key", "public"], [key], **o)
    end

    # The websnap binary's version, such as "0.1.0".
    def version
      out, status = Open3.capture2([binary, binary], "--version")
      raise LaunchError, "cannot run #{binary}: exit #{status.exitstatus}" unless status.success?

      out.split[1] or raise Websnap.error_for("protocol", "unexpected version output: #{out}")
    rescue SystemCallError => e
      raise LaunchError, "cannot run #{binary}: #{e.message}"
    end

    private

    SYNC = (TRUST + %i[peers keep_releases dry_run hooks retry_quarantined allow_http]).freeze
    private_constant :SYNC

    def check(opts, allowed)
      unknown = opts.keys - allowed - CALL
      raise ArgumentError, "unknown keyword#{"s" if unknown.size > 1}: #{unknown.join(", ")}" unless unknown.empty?
    end

    def trust(o)
      a = []
      list(a, "--trusted-key", o[:trusted_keys])
      a << "--require-signature" if o[:require_signature]
      a << "--require-release" if o[:require_release]
      a << "--allow-downgrade" if o[:allow_downgrade]
      opt(a, "--trust-root", o[:trust_root])
      opt(a, "--threshold", o[:threshold])
      opt(a, "--max-age", seconds(o[:max_age]))
      opt(a, "--state-dir", o[:state_dir])
      a
    end

    def sync_args(o)
      a = trust(o)
      opt(a, "--keep-releases", o[:keep_releases])
      a << "--allow-http" if o[:allow_http]
      opt(a, "--hooks", o[:hooks])
      a << "--retry-quarantined" if o[:retry_quarantined]
      list(a, "--peer", o[:peers])
      a << "--dry-run" if o[:dry_run]
      a
    end

    def opt(args, flag, value)
      # One word, so a value that starts with "-" stays a value.
      args.push("#{flag}=#{path(value)}") unless value.nil? || value == ""
    end

    def list(args, flag, values)
      Array(values).each { |v| args.push("#{flag}=#{path(v)}") }
    end

    def path(value)
      value.respond_to?(:to_path) ? value.to_path : value.to_s
    end

    def seconds(value)
      value && "#{value.to_f.ceil}s"
    end

    def now
      Process.clock_gettime(Process::CLOCK_MONOTONIC)
    end

    # Runs `websnap [global] <cmd...> [-- positional...]` and returns its
    # parsed JSON result (nil when it prints none). With +report+, a command
    # that prints its result and then fails (distribute, when nodes were not
    # updated) returns that result instead of raising.
    def run(cmd, positional, cancel: nil, timeout: nil, report: false, **_)
      args = ["--json"]
      opt(args, "--store", store)
      args << "--no-fsync" if no_fsync
      args << "--progress" if progress
      args.concat(cmd)
      # Positional values that start with "-" stay values.
      args.push("--", *positional.map { |p| path(p) }) unless positional.empty?
      environment = (env || {}).to_h.transform_keys(&:to_s).transform_values(&:to_s)

      begin
        # [binary, binary]: never a shell, whatever the arguments hold.
        stdin, stdout, stderr, waiter = Open3.popen3(environment, [binary, binary], *args)
      rescue SystemCallError => e
        raise LaunchError, "cannot run #{binary}: #{e.message}"
      end
      stdin.close
      out = Thread.new { stdout.read }
      diag = []
      err = Thread.new { stderr.each_line { |l| stderr_line(l.chomp, diag) } }

      status, cancelled = wait(waiter, cancel, timeout)
      # A child such as ssh may keep stderr open after an interrupt.
      [out, err].each { |t| t.join(cancelled ? cancel_grace : nil) || t.kill }
      [stdout, stderr].each { |io| io.close unless io.closed? }
      result(out.value.to_s, status, cancelled, diag, report)
    end

    def wait(waiter, cancel, timeout)
      deadline = timeout && now + timeout
      interrupted = nil
      until waiter.join(0.05)
        next unless interrupted || cancel&.cancelled? || (deadline && now >= deadline)

        if interrupted.nil?
          interrupted = now
          signal(waiter.pid, Gem.win_platform? ? :KILL : :INT)
        elsif now - interrupted > cancel_grace
          signal(waiter.pid, :KILL)
        end
      end
      [waiter.value, !interrupted.nil?]
    end

    def signal(pid, sig)
      Process.kill(sig, pid)
    rescue SystemCallError
      nil
    end

    def stderr_line(line, diag)
      if progress && line.start_with?('{"')
        p = JSON.parse(line, symbolize_names: true) rescue nil # rubocop:disable Style/RescueModifier
        if p.is_a?(Hash) && p[:phase]
          progress.call(p)
          return
        end
      end
      log&.call(line)
      diag << line
      diag.shift if diag.size > 20
    end

    def result(stdout, status, cancelled, diag, report = false)
      lines = stdout.lines.map(&:strip).select { |l| l.start_with?("{") }
      data = lines.last && JSON.parse(lines.last, symbolize_names: true)
      code = status.exitstatus
      if data.is_a?(Hash) && data[:error].is_a?(Hash)
        return JSON.parse(lines[-2], symbolize_names: true) if report && lines.size > 1

        e = data[:error]
        raise Websnap.error_for(e[:kind].to_s, e[:message].to_s, transient: e[:transient] == true, exit_code: code)
      end
      raise Websnap.error_for("cancelled", "operation cancelled", exit_code: code) if cancelled && !status.success?
      unless status.success?
        message = diag.join("\n").strip
        raise Websnap.error_for("io", message.empty? ? "websnap exited with #{status}" : message, exit_code: code)
      end
      data
    rescue JSON::ParserError => e
      raise Websnap.error_for("protocol", "unexpected output: #{e.message}")
    end
  end
end
