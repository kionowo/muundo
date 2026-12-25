/**
 * @name Resolved calls
 * @kind table
 * @id versus/rust-calls
 */

import rust

from Call call, Function target, Callable caller
where target = call.getStaticTarget() and caller = call.getEnclosingCallable()
select caller.getLocation().getFile().getRelativePath(), caller.getLocation().getStartLine(),
  caller.getLocation().getEndLine(), target.getLocation().getFile().getRelativePath(),
  target.getLocation().getStartLine(), target.getLocation().getEndLine()
