# frozen_string_literal: true

module Websnap
  # A failure reported by websnap. Rescue a subclass to handle one kind:
  #
  #   rescue Websnap::NotFoundError
  #
  # #kind is stable across releases ("integrity", "not_found", ...).
  class Error < StandardError
    # The failure kind, such as "integrity", "not_found" or "authentication".
    attr_reader :kind
    # The command's exit status, or nil when it did not exit normally.
    attr_reader :exit_code

    def initialize(message, kind: "io", transient: false, exit_code: nil)
      super(message)
      @kind = kind
      @transient = transient
      @exit_code = exit_code
    end

    # Whether the failure may go away when retried. Transfers already retry
    # transient failures a few times before failing.
    def transient?
      @transient
    end
  end

  # A file or store could not be read or written.
  class IoError < Error; end
  # An argument, path or option was rejected.
  class InvalidInputError < Error; end
  # The snapshot, reference, file or destination does not exist.
  class NotFoundError < Error; end
  # Content did not match its identity.
  class IntegrityError < Error; end
  # A size, count or depth limit was exceeded.
  class LimitError < Error; end
  # The format, version or operation is not supported.
  class UnsupportedError < Error; end
  # A signature, key, trust policy or credential was refused.
  class AuthenticationError < Error; end
  # The peer spoke the protocol wrongly.
  class ProtocolError < Error; end
  # The connection failed.
  class TransportError < Error; end
  # Another operation holds the store or release root, or a remote changed.
  class ConflictError < Error; end
  # The operation was cancelled; stores, outputs and release roots keep their
  # previous state.
  class CancelledError < Error; end
  # A server-side activation hook failed, timed out or could not start.
  class HookError < Error; end

  ERROR_CLASSES = {
    "io" => IoError,
    "invalid_input" => InvalidInputError,
    "not_found" => NotFoundError,
    "integrity" => IntegrityError,
    "limit" => LimitError,
    "unsupported" => UnsupportedError,
    "authentication" => AuthenticationError,
    "protocol" => ProtocolError,
    "transport" => TransportError,
    "conflict" => ConflictError,
    "cancelled" => CancelledError,
    "hook" => HookError
  }.freeze
  private_constant :ERROR_CLASSES

  # Builds the Error subclass for kind; unknown kinds give a plain Error.
  def self.error_for(kind, message, transient: false, exit_code: nil)
    ERROR_CLASSES.fetch(kind, Error).new(message, kind: kind, transient: transient, exit_code: exit_code)
  end

  # The websnap binary could not be started (not installed, not
  # executable). Not a Websnap::Error: websnap never ran.
  class LaunchError < StandardError; end
end
