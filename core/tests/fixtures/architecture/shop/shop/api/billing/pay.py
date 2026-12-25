"""Billing: the one place allowed to call the payment provider."""
import stripe


def charge(cents):
    return stripe.Charge.create(amount=cents)
