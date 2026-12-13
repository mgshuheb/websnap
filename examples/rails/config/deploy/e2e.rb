# The local server e2e/rails.sh starts.
server "127.0.0.1", user: ENV.fetch("DEPLOY_USER"), port: ENV.fetch("SSH_PORT").to_i, roles: %w[app web db]
set :deploy_to, ENV.fetch("DEPLOY_TO")
set :ssh_options, keys: [ENV.fetch("SSH_KEY")], auth_methods: %w[publickey],
                  user_known_hosts_file: ENV.fetch("KNOWN_HOSTS")
# websnap transfers use the system ssh.
set :websnap_ssh, "ssh -i #{ENV.fetch("SSH_KEY")} -o IdentitiesOnly=yes -o UserKnownHostsFile=#{ENV.fetch("KNOWN_HOSTS")}"
set :websnap_remote_command, ENV.fetch("WEBSNAP_REMOTE", "websnap")
set :app_port, ENV.fetch("APP_PORT").to_i
set :app_env, { "RAILS_FORCE_SSL" => "false" }
