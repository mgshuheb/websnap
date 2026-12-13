# frozen_string_literal: true

require "json"
require_relative "client"

module Websnap
  # A preset for Ruby on Rails applications: what to put in a snapshot, what
  # to record about it, and the hooks file a server needs to run it.
  #
  #   result = Websnap::Rails.pack(".", name: "production")
  #   ws.push("production", "ssh://deploy@web1/srv/shop", activate: true)
  #
  # The preset reads the application's files and never runs its code: build
  # (bundle install, assets:precompile) before packing.
  module Rails
    # Written by the application at run time, development-only, or secret.
    # Patterns with a "/" match from the application root.
    EXCLUDE = [
      "log/**", "tmp/**", "storage/**", "node_modules/**", "coverage/**", "public/system/**",
      "db/*.sqlite3", "db/*.sqlite3-*", ".byebug_history",
      # Secrets come from the server: a shared file or RAILS_MASTER_KEY.
      "config/master.key", "config/credentials/*.key"
    ].freeze

    # Shared between releases on the server (see #hooks).
    SHARED_DIRS = %w[log tmp storage public/system].freeze
    SHARED_FILES = %w[config/master.key].freeze

    module_function

    # Whether +dir+ looks like a Rails application.
    def detect(dir)
      File.file?(File.join(dir, "config", "application.rb")) && File.file?(File.join(dir, "Gemfile"))
    end

    # What to pack from the application in +dir+: { root:, exclude:, runtime:,
    # warnings: }. With +vendor: false+, vendor/bundle is left out and the
    # runtime records the install command to run on the server.
    def artifact(dir, vendor: true)
      dir = File.expand_path(dir.respond_to?(:to_path) ? dir.to_path : dir.to_s)
      raise Websnap.error_for("invalid_input", "#{dir}: not a Rails application (no config/application.rb or Gemfile)") unless detect(dir)

      lock_file = File.join(dir, "Gemfile.lock")
      unless File.file?(lock_file)
        raise Websnap.error_for("invalid_input", "#{dir}: no Gemfile.lock; run bundle lock and commit it")
      end

      lock = File.read(lock_file)
      exclude = EXCLUDE.dup
      warnings = []
      runtime = { "framework" => "rails" }
      if (v = lock[/^    rails \(([^)]+)\)$/, 1] || lock[/^    railties \(([^)]+)\)$/, 1])
        runtime["rails"] = v
      end
      ruby = lock[/^RUBY VERSION\n\s+ruby (\S+)/, 1]&.sub(/p\d+\z/, "")
      ruby ||= File.read(File.join(dir, ".ruby-version")).strip.delete_prefix("ruby-") if File.file?(File.join(dir, ".ruby-version"))
      runtime["ruby"] = ruby if ruby && !ruby.empty?
      if (v = lock[/^BUNDLED WITH\n\s+(\S+)/, 1])
        runtime["bundler"] = v
      end
      runtime["start"] = lock.match?(/^    puma \(/) ? "bundle exec puma -C config/puma.rb" : "bin/rails server"

      config = bundle_config(dir)
      unless config["BUNDLE_DEPLOYMENT"] == "true"
        warnings << "no deployment setting in .bundle/config; run bundle config set --local deployment true " \
                    "(and without \"development test\") before bundle install"
      end
      vendored = File.directory?(File.join(dir, "vendor", "bundle"))
      if vendor && vendored
        # Native extensions were compiled for this machine and this Ruby.
        runtime["platform"] = RUBY_PLATFORM
        runtime["ruby"] ||= RUBY_VERSION
      else
        exclude << "vendor/bundle/**"
        runtime["install"] = "bundle install"
        warnings << "no vendor/bundle; gems will be installed on the server" if vendor
      end
      if Dir.exist?(File.join(dir, "app", "assets")) && !Dir.exist?(File.join(dir, "public", "assets"))
        warnings << "no public/assets; run bin/rails assets:precompile before packing"
      end
      { root: dir, exclude: exclude, runtime: runtime, warnings: warnings }
    end

    # Packs the application in +dir+ with +client+. Takes Client#pack's
    # options (name:, signing_key:, ...) and +vendor:+; returns the pack
    # result with :runtime and :warnings added.
    def pack(dir, client: Client.new, vendor: true, exclude: [], **opts)
      a = artifact(dir, vendor: vendor)
      r = client.pack(a[:root], exclude: a[:exclude] + Array(exclude), runtime: a[:runtime], **opts)
      r.merge(runtime: a[:runtime], warnings: a[:warnings])
    end

    # The hooks file for a release root that runs a Rails application, as a
    # String of TOML. Install it on the server where only its owner can
    # write it, and pass it to websnap serve, sync or rollback with --hooks.
    #
    # shared_dirs:, shared_files:: paths linked from <root>/shared/ into each
    #   release (log, tmp, storage, public/system and config/master.key by
    #   default). Shared files must be created on the server first.
    # bundle_install:: run `bundle install` in the release (into the shared
    #   vendor/bundle) when the snapshot has no vendored gems
    # migrate:: run `bin/rails db:migrate` before each switch
    # rails_env:: RAILS_ENV for the commands above
    # restart:: after the switch, an argument list (["sudo", "systemctl",
    #   "restart", "shop"]) or a shell command run in <root>/current; a
    #   failure switches back
    # health_url:: after restarting, a URL that must answer with success
    #   within about 30 seconds, or the previous release is restored
    def hooks(shared_dirs: SHARED_DIRS, shared_files: SHARED_FILES, bundle_install: false, migrate: true,
              rails_env: "production", restart: nil, health_url: nil)
      dirs = shared_dirs.map(&:to_s)
      dirs += ["vendor/bundle"] if bundle_install && !dirs.include?("vendor/bundle")
      out = +"# Activation hooks for a Rails application. Generated by websnap-rails.\n"
      out << "shared_dirs = #{toml_array(dirs)}\n"
      out << "shared_files = #{toml_array(shared_files.map(&:to_s))}\n"
      steps = []
      steps << 'bundle check > /dev/null 2>&1 || bundle install' if bundle_install
      steps << "bin/rails db:migrate" if migrate
      unless steps.empty?
        script = ["set -eu", 'cd "$WEBSNAP_RELEASE"', 'RAILS_ENV="$1"', "export RAILS_ENV", *steps].join("\n")
        out << "\n# Before the switch, in the new release: a failure keeps the current release.\n"
        out << hook("before_activate", ["/bin/sh", "-c", script, "websnap-rails", rails_env.to_s],
                    timeout: bundle_install ? 1800 : 600)
      end
      case restart
      when nil then nil
      when String
        script = ["set -eu", 'cd "$WEBSNAP_ROOT/current"', 'RAILS_ENV="$1"', "export RAILS_ENV", restart].join("\n")
        out << "\n" << hook("after_activate", ["/bin/sh", "-c", script, "websnap-rails", rails_env.to_s],
                            timeout: 300, on_failure: "rollback")
      when Array
        raise ArgumentError, "restart: the command is empty" if restart.empty?

        out << "\n" << hook("after_activate", restart.map(&:to_s), timeout: 300, on_failure: "rollback")
      else
        raise ArgumentError, "restart: expected an argument list or a shell command"
      end
      if health_url
        unless health_url.to_s.match?(%r{\Ahttps?://[^\s]+\z})
          raise ArgumentError, "health_url: expected an http:// or https:// URL"
        end

        out << "\n# The new release must answer, or the previous one comes back.\n"
        out << hook("after_activate",
                    ["curl", "-fsS", "-o", "/dev/null", "--retry", "30", "--retry-delay", "1",
                     "--retry-connrefused", "--max-time", "5", health_url.to_s],
                    timeout: 120, on_failure: "rollback")
      end
      out
    end

    def bundle_config(dir)
      path = File.join(dir, ".bundle", "config")
      return {} unless File.file?(path)

      File.read(path).scan(/^(BUNDLE_\w+):\s*"?([^"\n]*)"?\s*$/).to_h
    end

    def hook(event, command, timeout:, on_failure: nil)
      s = +"[[#{event}]]\ncommand = #{toml_array(command)}\ntimeout = #{timeout}\n"
      s << "on_failure = \"#{on_failure}\"\n" if on_failure
      s
    end

    # JSON strings are valid TOML basic strings.
    def toml_array(values)
      "[#{values.map { |v| JSON.generate(v.to_s) }.join(", ")}]"
    end

    private_class_method :bundle_config, :hook, :toml_array
  end
end
