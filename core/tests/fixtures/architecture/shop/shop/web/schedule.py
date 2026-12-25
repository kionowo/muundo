"""The web application hands the worker a callback."""
from shop.web.pages import notify
from shop.worker.jobs import run


def schedule():
    return run(notify)
