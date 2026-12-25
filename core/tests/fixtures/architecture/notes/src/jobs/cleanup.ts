// Background jobs.
import Stripe from "stripe";
import { deleteNote } from "@repo/notes";
import { renderTitle } from "../ui/page";

export function refund(id: string): unknown {
  return new Stripe("key").refunds.create({ charge: id });
}

export function sweep(): string {
  return deleteNote(2);
}

export function title(): string {
  return renderTitle();
}

export function runLater(cb: () => void): void {
  cb();
}
