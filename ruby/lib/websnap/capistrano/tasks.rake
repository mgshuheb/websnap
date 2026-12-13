# frozen_string_literal: true

# Evaluated by Websnap::Capistrano#define_tasks: self is the plugin.

require "securerandom"
require "shellwords"
require "stringio"

plugin = self

namespace :websnap do
  desc "Check that each server can receive releases, and install its hooks file"
  task :check do
    if Rake::Task.task_defined?("deploy:symlink:release")
      raise "websnap manages releases/ and current itself: remove require \"capistrano/deploy\" " \
            "and any SCM plugin from the Capfile"
    end
    hooks = plugin.websnap_hooks_file
    deploy_to = fetch(:deploy_to)
    shared = File.join(deploy_to, "shared")
    on release_roles(:all) do |host|
      execute plugin.websnap_remote("--version")
      execute "mkdir -p #{Shellwords.escape(shared)}"
      fetch(:linked_files).each do |file|
        path = File.join(shared, file)
        next if test("[ -f #{Shellwords.escape(path)} ]")

        error "#{host}: #{path} does not exist; upload it before deploying, it is linked into every release"
        exit 1
      end
      next unless hooks

      target = fetch(:websnap_hooks)
      tmp = "#{target}.#{SecureRandom.hex(4)}"
      upload! StringIO.new(hooks), tmp
      execute "chmod 600 #{Shellwords.escape(tmp)} && mv #{Shellwords.escape(tmp)} #{Shellwords.escape(target)}"
    end
  end

  desc "Build and pack the application, then send it to every server without activating it"
  task :update do
    dir = File.expand_path(fetch(:websnap_dir))
    run_locally do
      fetch(:websnap_build).each do |cmd|
        argv = Array(cmd).map(&:to_s)
        info "build: #{argv.join(" ")}"
        next if system({ "RAILS_ENV" => fetch(:rails_env).to_s }, *argv, chdir: dir)

        raise "build command failed: #{argv.join(" ")}"
      end
    end
    client = plugin.websnap_client
    opts = { signing_key: fetch(:websnap_signing_key) }.compact
    packed = if Websnap::Rails.detect(dir)
               Websnap::Rails.pack(dir, client: client, vendor: fetch(:websnap_vendor), **opts)
             else
               client.pack(dir, **opts).merge(warnings: [])
             end
    snapshot = packed[:snapshot]
    set :websnap_snapshot, snapshot
    set :current_revision, snapshot
    run_locally do
      packed[:warnings].each { |w| warn "websnap: #{w}" }
      info "packed #{snapshot} (#{packed[:files]} files, #{packed[:new_blobs]} new objects)"
    end

    servers = release_roles(:all)
    results = servers.map do |server|
      Thread.new do
        [server, client.push(snapshot, plugin.websnap_url(server))]
      rescue Websnap::Error, Websnap::LaunchError => e
        [server, e]
      end
    end.map(&:value)
    run_locally do
      results.each do |server, r|
        next if r.is_a?(Exception)

        info "#{server}: sent #{r[:payload_bytes]} bytes in #{r[:objects_sent]} objects"
      end
    end
    failed = results.select { |_, r| r.is_a?(Exception) }
    unless failed.empty?
      raise "websnap push failed: " + failed.map { |s, e| "#{s}: #{e.message}" }.join("; ")
    end
  end

  desc "Switch every server to the release sent by websnap:update"
  task :activate do
    # deploy:rollback publishes too; websnap:revert has switched already.
    next unless fetch(:deploying)

    snapshot = fetch(:websnap_snapshot) or raise "no snapshot: websnap:update has not run"
    on release_roles(:all) do
      execute plugin.websnap_remote("rollback", "--root", fetch(:deploy_to), "--keep-releases",
                                    fetch(:keep_releases), *plugin.websnap_hooks_args, "--", snapshot)
    end
    hex = snapshot.delete_prefix("b3:")
    set :release_path, Pathname.new(fetch(:deploy_to)).join("releases", hex)
  end

  desc "Switch every server back to its previous release (or ROLLBACK_RELEASE)"
  task :revert do
    target = fetch(:rollback_release, ENV.fetch("ROLLBACK_RELEASE", nil))
    on release_roles(:all) do
      args = ["rollback", "--root", fetch(:deploy_to), *plugin.websnap_hooks_args]
      args += ["--", target] if target
      execute plugin.websnap_remote(*args)
    end
  end

  desc "Show the active release on every server"
  task :current do
    on release_roles(:all) do |host|
      info "#{host}: #{capture(plugin.websnap_remote("current", "--root", fetch(:deploy_to)))}"
    end
  end

  desc "Print the hooks file websnap installs on each server"
  task :hooks do
    puts plugin.websnap_hooks_file || "# websnap does not manage the hooks file (websnap_manage_hooks is false)"
  end
end
