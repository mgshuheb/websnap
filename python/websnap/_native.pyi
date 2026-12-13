from typing import Callable

class CancelToken:
    """Cancels the operations it is passed to, from any thread."""

    def __init__(self) -> None: ...
    def cancel(self) -> None:
        """Requests cancellation; operations stop at their next checkpoint and raise ``CancelledError``."""
    @property
    def cancelled(self) -> bool: ...

def call(
    op: str,
    args: list[str | None],
    options: str | None = None,
    progress: Callable[[str, int, int], None] | None = None,
    cancel: CancelToken | None = None,
) -> str: ...
def version() -> str: ...
