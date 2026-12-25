// Billing: the one place allowed to call the payment provider.
import Stripe from "stripe";

export function charge(cents: number): unknown {
  return new Stripe("key").charges.create({ amount: cents });
}
