# frozen_string_literal: true

require_relative "test_helper"
require "json"
require "pathname"
require "websnap/rails"

class RailsTest < WebsnapTest
  LOCK = <<~LOCK
    GEM
      remote: https://rubygems.org/
      specs:
        puma (7.1.0)
        rails (8.1.4.1)

    PLATFORMS
      x86_64-linux

    DEPENDENCIES
      puma
      rails

    BUNDLED WITH
       2.6.9
  LOCK

  # A built application as the preset sees it; bin/rails only records how
  # it was called.
  def rails_app(dir = path("shop"))
    files = {
      "Gemfile" => "source \"https://rubygems.org\"\ngem \"rails\"\n",
      "Gemfile.lock" => LOCK,
      ".ruby-version" => "ruby-3.3.6\n",
      ".bundle/config" => "---\nBUNDLE_DEPLOYMENT: \"true\"\nBUNDLE_WITHOUT: \"development:test\"\n",
      "config/application.rb" => "module Shop; end\n",
      "config/master.key" => "0123456789abcdef\n",
      "config/credentials/production.key" => "fedcba\n",
      "app/assets/stylesheets/app.css" => "body{}\n",
      "public/assets/app-1a2b.css" => "body{}\n",
      "vendor/bundle/ruby/3.3.0/gems/rack-3.2.0/lib/rack.rb" => "module Rack; end\n",
      "log/production.log" => "old\n",
      "tmp/cache/bootsnap" => "x",
      "storage/development.sqlite3" => "db",
      "db/development.sqlite3" => "db",
      "db/migrate/1_create_items.rb" => "class CreateItems; end\n",
      "bin/rails" => "#!/bin/sh\necho \"$RAILS_ENV $*\" >> log/rails-calls.log\n"
    }
    files.each do |rel, body|
      FileUtils.mkdir_p(File.dirname(File.join(dir, rel)))
      File.write(File.join(dir, rel), body)
    end
    File.chmod(0o755, File.join(dir, "bin/rails"))
    dir
  end

  def entries(ws, snapshot)
    ws.inspect_snapshot(snapshot, files: true)[:entries].map { |e| e[:path] }
  end

  def test_artifact_and_pack
    ws = client
    dir = rails_app
    a = Websnap::Rails.artifact(Pathname(dir))
    assert_equal({ "framework" => "rails", "rails" => "8.1.4.1", "ruby" => "3.3.6", "bundler" => "2.6.9",
                   "start" => "bundle exec puma -C config/puma.rb", "platform" => RUBY_PLATFORM }, a[:runtime])
    assert_empty a[:warnings]

    r = Websnap::Rails.pack(dir, client: ws, name: "shop")
    paths = entries(ws, "shop")
    %w[config/master.key config/credentials/production.key log/production.log tmp/cache storage/development.sqlite3
       db/development.sqlite3].each { |p| refute_includes paths, p }
    %w[log tmp storage public/assets/app-1a2b.css .bundle/config vendor/bundle/ruby/3.3.0/gems/rack-3.2.0/lib/rack.rb
       db/migrate/1_create_items.rb bin/rails].each { |p| assert_includes paths, p }
    assert_equal a[:runtime], r[:runtime]
    assert_equal a[:runtime].transform_keys(&:to_sym), ws.inspect_snapshot("shop")[:descriptor][:runtime]

    lean = Websnap::Rails.pack(dir, client: ws, vendor: false)
    refute(entries(ws, lean[:snapshot]).any? { |p| p.start_with?("vendor/bundle/") })
    assert_equal "bundle install", lean[:runtime]["install"]
    refute lean[:runtime].key?("platform")
  end

  def test_warnings_and_refusals
    dir = rails_app
    FileUtils.rm_rf(File.join(dir, "public/assets"))
    FileUtils.rm_rf(File.join(dir, "vendor"))
    File.write(File.join(dir, ".bundle/config"), "---\n")
    w = Websnap::Rails.artifact(dir)[:warnings].join("\n")
    assert_includes w, "assets:precompile"
    assert_includes w, "deployment"
    assert_includes w, "installed on the server"

    File.delete(File.join(dir, "Gemfile.lock"))
    assert_raises(Websnap::InvalidInputError) { Websnap::Rails.artifact(dir) }
    assert_raises(Websnap::InvalidInputError) { Websnap::Rails.artifact(path) }
    refute Websnap::Rails.detect(path)
  end

  def test_hooks_file
    toml = Websnap::Rails.hooks(restart: %w[sudo systemctl restart shop], health_url: "http://127.0.0.1:3000/up")
    assert_includes toml, %(shared_dirs = ["log", "tmp", "storage", "public/system"])
    assert_includes toml, %(shared_files = ["config/master.key"])
    assert_includes toml, %(command = ["sudo", "systemctl", "restart", "shop"])
    assert_includes toml, "bin/rails db:migrate"
    assert_equal 2, toml.scan('on_failure = "rollback"').size
    bare = Websnap::Rails.hooks(migrate: false, shared_dirs: ["log"], shared_files: [])
    refute_includes bare, "before_activate"
    assert_includes Websnap::Rails.hooks(bundle_install: true), %("vendor/bundle")
    assert_raises(ArgumentError) { Websnap::Rails.hooks(health_url: "file:///etc/passwd") }
    assert_raises(ArgumentError) { Websnap::Rails.hooks(restart: []) }
    # Values are data in the file, whatever they contain.
    odd = Websnap::Rails.hooks(rails_env: %(prod"\n[[x]]), migrate: true)
    assert_includes odd, %("prod\\"\\n[[x]]")
  end

  # The generated file, applied by websnap: shared links, migrations in the
  # new release, a restart in current/, and the shared database kept.
  def test_hooks_activate_a_release
    skip "shared paths need symbolic links" if Gem.win_platform?
    ws = client
    root = path("srv")
    hooks = path("hooks.toml")
    File.write(hooks, Websnap::Rails.hooks(restart: "bin/rails restart"))
    File.chmod(0o600, hooks)
    a = Websnap::Rails.pack(rails_app, client: ws)
    ws.push(a[:snapshot], root)
    # The master key is a shared file: activation waits for it.
    e = assert_raises(Websnap::InvalidInputError) { ws.rollback(root, a[:snapshot], hooks: hooks) }
    assert_includes e.message, "master.key"
    assert_nil ws.current(root)

    FileUtils.mkdir_p(File.join(root, "shared/config"))
    File.write(File.join(root, "shared/config/master.key"), "server key\n")
    ws.rollback(root, a[:snapshot], hooks: hooks)
    current = ws.current(root)[:dir]
    assert_equal "server key\n", File.read(File.join(current, "config/master.key"))
    assert File.symlink?(File.join(current, "storage"))
    assert_equal ["production db:migrate", "production restart"],
                 File.readlines(File.join(root, "shared/log/rails-calls.log"), chomp: true)

    File.write(File.join(root, "shared/storage/production.sqlite3"), "data")
    File.write(File.join(path("shop"), "db/migrate/2_add_price.rb"), "class AddPrice; end\n")
    b = Websnap::Rails.pack(path("shop"), client: ws)
    ws.push(b[:snapshot], root)
    ws.rollback(root, b[:snapshot], hooks: hooks)
    assert_equal "data", File.read(File.join(ws.current(root)[:dir], "storage/production.sqlite3"))
    ws.rollback(root, hooks: hooks)
    assert_equal a[:snapshot], ws.current(root)[:snapshot]
    assert_equal 6, File.readlines(File.join(root, "shared/log/rails-calls.log")).size
  end

  def test_command_line
    skip "runs exe/websnap-rails with a POSIX shell" if Gem.win_platform?
    exe = File.expand_path("../exe/websnap-rails", __dir__)
    lib = File.expand_path("../lib", __dir__)
    dir = rails_app
    out = IO.popen([RbConfig.ruby, "-I", lib, exe, "pack", dir, "--json", "--binary", self.class.binary,
                    "--store", path("store"), "--name", "web", "--push", path("srv")], err: File::NULL, &:read)
    assert $?.success?, out
    r = JSON.parse(out)
    assert_equal "8.1.4.1", r["runtime"]["rails"]
    refute r["push"]["activated"]
    hooks = IO.popen([RbConfig.ruby, "-I", lib, exe, "hooks", "--shared-dir", "log", "--no-migrate"], &:read)
    assert_equal "shared_dirs = [\"log\"]", hooks.lines[1].chomp
    IO.popen([RbConfig.ruby, "-I", lib, exe, "hooks", "--health-url", "ftp://x"], err: %i[child out], &:read)
    assert_equal 2, $?.exitstatus
  end
end
