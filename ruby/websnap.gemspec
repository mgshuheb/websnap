# frozen_string_literal: true

require_relative "lib/websnap/version"

Gem::Specification.new do |s|
  s.name = "websnap"
  s.version = Websnap::VERSION
  s.summary = "Incremental, verifiable artifact distribution"
  s.description = "Ruby bindings for WebSnap: package directories as content-addressed snapshots, " \
                  "verify and sign them, and distribute them to release roots over SSH and to object " \
                  "storage, moving only the content the destination lacks. Drives the websnap binary."
  s.authors = ["Mo Shuheb"]
  s.license = "Apache-2.0"
  s.homepage = "https://github.com/mgshuheb/websnap"
  s.metadata = {
    "source_code_uri" => "https://github.com/mgshuheb/websnap/tree/main/ruby",
    "changelog_uri" => "https://github.com/mgshuheb/websnap/blob/main/CHANGELOG.md",
    "bug_tracker_uri" => "https://github.com/mgshuheb/websnap/issues",
    "rubygems_mfa_required" => "true"
  }
  s.required_ruby_version = ">= 3.1"
  s.files = Dir["lib/**/*.{rb,rake}"] + Dir["exe/*"] + ["README.md", "LICENSE"]
  s.bindir = "exe"
  s.executables = ["websnap-rails"]
  s.require_paths = ["lib"]
end
