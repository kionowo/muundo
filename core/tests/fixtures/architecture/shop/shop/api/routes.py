"""The API: answers the web application, uses its store and billing."""
from fastapi import FastAPI

from shop.api.billing.pay import charge
from shop.api.store.orders import load_orders

app = FastAPI()


@app.get("/api/orders")
def list_orders():
    return load_orders()


@app.post("/api/pay")
def pay(cents):
    return charge(cents)
