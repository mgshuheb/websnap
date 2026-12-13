# Rails example

A Rails 8.1 application (`rails new --minimal` with an `Item` scaffold) that
CI deploys with Capistrano and websnap (`e2e/rails.sh`).

Build it the way the preset expects, then pack or deploy:

```sh
bundle config set --local deployment true
bundle config set --local without "development test"
bundle install
RAILS_ENV=production bin/rails assets:precompile

websnap-rails pack . --name shop                # a snapshot, gems and assets included
cap production deploy                           # or with Capistrano (see Capfile)
```

The production database is `storage/production.sqlite3`, in a directory the
server shares between releases. `RAILS_FORCE_SSL=false` serves plain HTTP for
the test.
