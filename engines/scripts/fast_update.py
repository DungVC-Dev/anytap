"""anytap updates through npm: the engines have nothing to announce or lock."""

from contextlib import contextmanager


@contextmanager
def runtime_lock():
    yield


def print_notice(*_args, **_kwargs) -> None:
    pass
