"""Background jobs."""
import stripe

from shop.web.pages import render_title


def refund(charge_id):
    return stripe.Refund.create(charge=charge_id)


def title():
    return render_title()


def run(on_done):
    return on_done()
