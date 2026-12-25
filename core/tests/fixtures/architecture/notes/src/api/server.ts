// The API: answers the UI over HTTP.
import express from "express";
import { listNotes } from "./repo/notes";
import { charge } from "./billing/pay";

const app = express();

app.get("/api/notes", (_req, res) => {
  res.send(listNotes());
});

app.post("/api/pay", (_req, res) => {
  res.send(charge(100));
});
