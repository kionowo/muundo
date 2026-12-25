"""What a customer sees."""

from store import load_catalog, price_of


def show(name):
    """One product page."""
    price = price_of(name)
    if price is None:
        return "not sold here"
    return f"{name}: {price}"


def index():
    """Every product, one line each."""
    return "\n".join(show(name) for name in sorted(load_catalog()))
