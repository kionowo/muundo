// The UI hands the jobs a callback.
import { runLater } from "../jobs/cleanup";
import { onDone } from "./page";

export function schedule(): void {
  runLater(onDone);
}
