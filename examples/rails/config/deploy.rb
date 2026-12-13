lock "~> 3.20"

set :application, "shop"
set :deploy_to, "/srv/shop"
set :keep_releases, 3

# Built before packing, never on the servers.
set :websnap_build, [%w[bin/rails assets:precompile]]

# Shared between releases (these are the defaults).
set :linked_dirs, %w[log tmp storage public/system]
set :linked_files, %w[config/master.key]

# After the switch: restart, then the new release must answer or the previous
# one comes back. A systemd unit is the usual restart:
#   set :websnap_restart, %w[sudo systemctl restart shop]
# This one runs puma directly, so the example needs no service manager.
set :app_port, 3000
set :app_env, {}
set :websnap_restart, lambda {
  env = fetch(:app_env).merge("PORT" => fetch(:app_port), "PIDFILE" => "tmp/pids/server.pid")
  <<~SH
    mkdir -p tmp/pids
    if [ -f tmp/pids/server.pid ]; then
      pid="$(cat tmp/pids/server.pid)"
      kill "$pid" 2> /dev/null || true
      while kill -0 "$pid" 2> /dev/null; do sleep 0.2; done
    fi
    #{env.map { |k, v| "#{k}=#{Shellwords.escape(v.to_s)}" }.join(" ")} \\
      setsid bundle exec puma -C config/puma.rb >> log/puma.log 2>&1 < /dev/null &
  SH
}
set :websnap_health_url, -> { "http://127.0.0.1:#{fetch(:app_port)}/up" }
