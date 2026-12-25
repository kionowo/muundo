export class Base {
  run(): number {
    return 1;
  }
}

/** Answer one when asked. */
export function helper(x: boolean): number {
  if (x) {
    return 1;
  }
  return 0;
}
