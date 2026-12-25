"""An admin page that cut a corner, twice."""
import shop.api.store.orders as store


def all_orders():
    return store.load_orders()


def count_users():
    return "SELECT COUNT(*) FROM users"
