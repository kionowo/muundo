"""The store: the one place allowed to write SQL."""


def load_orders():
    return "SELECT id, total FROM orders"


def save_order(order):
    return "INSERT INTO orders (id) VALUES (?)"
