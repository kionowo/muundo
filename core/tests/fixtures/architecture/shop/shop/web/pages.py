"""The web application: talks to the API over HTTP."""
import requests

from shop.shared.fmt import money


def render_title():
    return "Shop"


def notify():
    return None


def show_orders():
    return requests.get("/api/orders")


def show_total(cents):
    return money(cents)


def shortcut():
    from shop.api.store.orders import load_orders

    return load_orders()


def show_saved(repo, order):
    return repo.save_order(order)
