"""Where the catalog lives."""

PRICES = {"tea": 4, "coffee": 5}


def load_catalog():
    """Every product and its price."""
    return dict(PRICES)


def price_of(name):
    """The price of one product, or None."""
    return load_catalog().get(name)
