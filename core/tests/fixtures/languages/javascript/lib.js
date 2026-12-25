export class Base {
  run() {
    return 1;
  }
}

/** Answer one when asked. */
export function helper(x) {
  if (x) {
    return 1;
  }
  return 0;
}
