# frozen_string_literal: true

require "capistrano/plugin"
require "capistrano/scm/plugin"
require_relative "../websnap"
require_relative "rails"
require "pathname"

module Websnap
  # Capistrano deployments with websnap instead of a git checkout on each
  # server. The application is packed once on the deploying machine (after
  # an optional build), each server receives only the content it lacks, and
  # every server switches with websnap's atomic activation in
  # deploy:publishing.
  #
  #   # Capfile, instead of capistrano/deploy and an SCM plugin
  #   require "capistrano/setup"
  #   require "websnap/capistrano"
  #   install_plugin Websnap::Capistrano
  #
  # The release root on each server is deploy_to: releases/, current and
  # shared/ keep Capistrano's layout, so tasks that work in current_path keep
  # working. Settings, with their defaults:
  #
  # websnap_dir:: "." - the application to pack
  # websnap_build:: [] - argument lists run in websnap_dir before packing,
  #   such as [%w[bin/rails assets:precompile]]; never through a shell
  # websnap_vendor:: true - ship vendor/bundle when present; false installs
  #   gems on each server instead
  # websnap_signing_key:: nil - a secret key file to sign each snapshot with
  # websnap_binary:: "websnap", websnap_store:: nil - the local websnap
  # websnap_remote_command:: "websnap" - websnap on the servers
  # websnap_ssh:: nil - the ssh command for transfers (WEBSNAP_SSH); they use
  #   the system ssh with its configuration, agent and known_hosts
  # linked_dirs, linked_files:: shared paths (log, tmp, storage,
  #   public/system; config/master.key)
  # websnap_migrate:: true for a Rails application - bin/rails db:migrate
  #   before each switch
  # websnap_restart:: nil - after the switch, a shell command run in
  #   current_path or an argument list; a failure switches back
  # websnap_health_url:: nil - a URL that must answer after the switch, or
  #   the previous release comes back
  # websnap_hooks:: "#{deploy_to}/hooks.toml" - the hooks file on each
  #   server; websnap_manage_hooks (true) writes it from the settings above,
  #   false leaves a file you manage in place, and nil runs no hooks
  class Capistrano < ::Capistrano::SCM::Plugin
    def set_defaults
      set_if_empty :websnap_dir, "."
      set_if_empty :websnap_build, []
      set_if_empty :websnap_vendor, true
      set_if_empty :websnap_signing_key, nil
      set_if_empty :websnap_binary, "websnap"
      set_if_empty :websnap_store, nil
      set_if_empty :websnap_remote_command, "websnap"
      set_if_empty :websnap_ssh, nil
      set_if_empty :linked_dirs, Websnap::Rails::SHARED_DIRS
      set_if_empty :linked_files, Websnap::Rails::SHARED_FILES
      set_if_empty :rails_env, "production"
      set_if_empty :websnap_migrate, -> { Websnap::Rails.detect(fetch(:websnap_dir)) }
      set_if_empty :websnap_restart, nil
      set_if_empty :websnap_health_url, nil
      set_if_empty :websnap_hooks, -> { File.join(fetch(:deploy_to), "hooks.toml") }
      set_if_empty :websnap_manage_hooks, true
    end

    def define_tasks
      unless Rake::Task.task_defined?("deploy:starting")
        load Gem.find_files("capistrano/tasks/framework.rake").first ||
             raise(LoadError, "capistrano/tasks/framework.rake not found")
      end
      eval_rakefile File.expand_path("capistrano/tasks.rake", __dir__)
    end

    def register_hooks
      after "deploy:starting", "websnap:check"
      after "deploy:updating", "websnap:update"
      after "deploy:publishing", "websnap:activate"
      after "deploy:reverting", "websnap:revert"
    end

    # The local client, as the settings describe it.
    def websnap_client
      env = {}
      env["WEBSNAP_SSH"] = fetch(:websnap_ssh) if fetch(:websnap_ssh)
      env["WEBSNAP_REMOTE_COMMAND"] = fetch(:websnap_remote_command)
      Websnap::Client.new(binary: fetch(:websnap_binary), store: fetch(:websnap_store), env: env,
                          log: ->(line) { warn line })
    end

    # ssh://[user@]host[:port]/deploy_to for a Capistrano server.
    def websnap_url(server)
      path = fetch(:deploy_to).to_s
      raise ArgumentError, "deploy_to must be an absolute path, not #{path.inspect}" unless path.start_with?("/")

      host = server.hostname.include?(":") ? "[#{server.hostname}]" : server.hostname
      "ssh://#{"#{server.user}@" if server.user}#{host}#{":#{server.port}" if server.port}#{path}"
    end

    # The hooks file for these settings, or nil when websnap does not manage it.
    def websnap_hooks_file
      return nil unless fetch(:websnap_hooks) && fetch(:websnap_manage_hooks)

      Websnap::Rails.hooks(
        shared_dirs: fetch(:linked_dirs), shared_files: fetch(:linked_files),
        bundle_install: !fetch(:websnap_vendor), migrate: fetch(:websnap_migrate), rails_env: fetch(:rails_env),
        restart: fetch(:websnap_restart), health_url: fetch(:websnap_health_url)
      )
    end

    # A remote websnap command line with every argument quoted for the shell.
    def websnap_remote(*args)
      [fetch(:websnap_remote_command), *args].map { |a| Shellwords.escape(a.to_s) }.join(" ")
    end

    # --hooks FILE when a hooks file is in use.
    def websnap_hooks_args
      fetch(:websnap_hooks) ? ["--hooks", fetch(:websnap_hooks)] : []
    end
  end
end
