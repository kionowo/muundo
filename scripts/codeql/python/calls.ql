/**
 * @name Resolved calls
 * @kind table
 * @id versus/python-calls
 */

import python
import semmle.python.dataflow.new.internal.DataFlowDispatch as D

from D::DataFlowCall call, D::DataFlowCallable target, Function callee
where
  target = D::viableCallable(call) and
  callee = target.getScope()
select call.getLocation().getFile().getRelativePath(), call.getLocation().getStartLine(),
  callee.getLocation().getFile().getRelativePath(), callee.getLocation().getStartLine(),
  callee.getName()
