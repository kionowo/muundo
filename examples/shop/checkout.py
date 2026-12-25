"""What a customer pays."""

from store import price_of


def total(basket):
    """The sum of a basket, refusing what is not sold."""
    amount = 0
    for name, count in basket.items():
        price = price_of(name)
        if price is None:
            raise ValueError(name)
        if count < 0:
            raise ValueError(count)
        amount += price * count
    return amount
