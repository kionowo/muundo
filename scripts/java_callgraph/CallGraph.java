// Where does every call in a Java tree go? javac's own resolver answers.
//
// An annotation processor is the only way to reach the compiler's symbol table
// without forking javac: `Trees` hands back the element a call resolved to,
// and `Trees.getPath` hands back where that element is WRITTEN — file and
// line, the same key `corpus_rust.py`, `corpus_go.py` and `corpus_ts.py` use,
// so no name has to be matched between two vocabularies.
//
// One JSON object per line, into the file named by `-Acallgraph.out=<path>`:
// {file, line, name, target, targetLine}. `target` is the declaring file, or
// null when the call reaches something this compilation does not have the
// source of — a jar, or the JDK.
//
//   javac -proc:only -processor CallGraph -Acallgraph.out=/tmp/calls.jsonl …

import com.sun.source.tree.*;
import com.sun.source.util.*;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.util.*;
import javax.annotation.processing.*;
import javax.lang.model.SourceVersion;
import javax.lang.model.element.*;

@SupportedAnnotationTypes("*")
@SupportedOptions("callgraph.out")
public class CallGraph extends AbstractProcessor {
    private Trees trees;
    private Writer out;

    @Override
    public SourceVersion getSupportedSourceVersion() {
        return SourceVersion.latestSupported();
    }

    @Override
    public synchronized void init(ProcessingEnvironment env) {
        super.init(env);
        trees = Trees.instance(env);
        String path = env.getOptions().get("callgraph.out");
        try {
            out = new OutputStreamWriter(new FileOutputStream(path, true), StandardCharsets.UTF_8);
        } catch (IOException e) {
            throw new RuntimeException(e);
        }
    }

    @Override
    public boolean process(Set<? extends TypeElement> annotations, RoundEnvironment round) {
        for (Element root : round.getRootElements()) {
            TreePath path = trees.getPath(root);
            if (path == null) {
                continue;
            }
            new Visitor(path.getCompilationUnit()).scan(path, null);
        }
        if (round.processingOver()) {
            try {
                out.flush();
                out.close();
            } catch (IOException e) {
                throw new RuntimeException(e);
            }
        }
        return false;
    }

    /** One compilation unit's calls, each resolved through the compiler. */
    private final class Visitor extends TreePathScanner<Void, Void> {
        private final CompilationUnitTree unit;
        private final SourcePositions positions;

        Visitor(CompilationUnitTree unit) {
            this.unit = unit;
            this.positions = trees.getSourcePositions();
        }

        @Override
        public Void visitMethodInvocation(MethodInvocationTree node, Void ignored) {
            ExpressionTree select = node.getMethodSelect();
            Element target = trees.getElement(getCurrentPath());
            // `this(...)` and `super(...)` are calls to a CONSTRUCTOR, and a
            // constructor is named after its class. The source writes the
            // keyword; both sides key on the class, which is what the call
            // reaches and what the other side calls it.
            String name = simpleName(select);
            if ((name.equals("this") || name.equals("super")) && target != null) {
                name = target.getEnclosingElement().getSimpleName().toString();
            }
            // AN ARGUMENT WHOSE TYPE DID NOT COMPILE decides nothing. With a
            // generated class missing from the tree, javac still picks an
            // overload — the first applicable to an erroneous type — and
            // reported that pick as the truth. It is not; the compiler could
            // not know, and neither can this oracle.
            if (anArgumentIsErroneous(node)) {
                target = null;
            }
            record(select, name, target);
            return super.visitMethodInvocation(node, ignored);
        }

        /** Whether any argument's type is one javac could not resolve. */
        private boolean anArgumentIsErroneous(MethodInvocationTree node) {
            for (ExpressionTree argument : node.getArguments()) {
                javax.lang.model.type.TypeMirror type =
                        trees.getTypeMirror(new TreePath(getCurrentPath(), argument));
                if (type == null || type.getKind() == javax.lang.model.type.TypeKind.ERROR) {
                    return true;
                }
            }
            return false;
        }

        @Override
        public Void visitNewClass(NewClassTree node, Void ignored) {
            // `new Thing()` names the CONSTRUCTOR; muundo names the type, and
            // its entity is the class. Report the class, so the two meet.
            //
            // The TYPE WRITTEN, not the constructor's enclosing element. An
            // anonymous subclass — `new Base<T>(a, b) { … }`, which gson uses
            // for every one of its adapters — has the ANONYMOUS class as that
            // enclosing element, and its declaration is the call site itself.
            // 125 sites compared muundo's answer about `Base` with the
            // harness's answer about the expression it sat in.
            Tree named = node.getIdentifier();
            record(named, simpleName(named),
                   trees.getElement(new TreePath(getCurrentPath(), named)));
            return super.visitNewClass(node, ignored);
        }

        /** The name the source writes at the call — `a.b.run` is `run`. */
        private String simpleName(Tree tree) {
            String text = tree.toString();
            int dot = text.lastIndexOf('.');
            String tail = dot < 0 ? text : text.substring(dot + 1);
            int angle = tail.indexOf('<');
            return angle < 0 ? tail : tail.substring(0, angle);
        }

        /** The line a tree's name ENDS on, which is the line it is written on. */
        private long lineOf(Tree tree, boolean end) {
            long at = end
                    ? positions.getEndPosition(unit, tree)
                    : positions.getStartPosition(unit, tree);
            return at < 0 ? -1 : unit.getLineMap().getLineNumber(at);
        }

        /// The declaration the call is made FROM: the enclosing method, or the
        /// class when the call sits in a field initialiser.
        private long enclosingLine() {
            for (TreePath path = getCurrentPath(); path != null; path = path.getParentPath()) {
                Tree leaf = path.getLeaf();
                if (leaf instanceof MethodTree || leaf instanceof ClassTree) {
                    return lineOf(leaf, false);
                }
            }
            return -1;
        }

        private void record(Tree at, String name, Element target) {
            long line = lineOf(at, true);
            if (line < 0) {
                return;
            }
            String file = null;
            long targetLine = -1;
            TreePath where = target == null ? null : trees.getPath(target);
            if (where != null) {
                file = where.getCompilationUnit().getSourceFile().toUri().getPath();
                CompilationUnitTree declaring = where.getCompilationUnit();
                long start = trees.getSourcePositions().getStartPosition(declaring, where.getLeaf());
                targetLine = start < 0 ? -1 : declaring.getLineMap().getLineNumber(start);
            }
            write(unit.getSourceFile().toUri().getPath(), line, name, file, targetLine,
                  enclosingLine());
        }
    }

    /** One JSON object, one line. Hand-written: a processor has no dependencies. */
    private void write(String file, long line, String name, String target, long targetLine,
                       long callerLine) {
        StringBuilder row = new StringBuilder("{\"file\":");
        quote(row, file);
        row.append(",\"line\":").append(line).append(",\"name\":");
        quote(row, name);
        row.append(",\"target\":");
        if (target == null) {
            row.append("null");
        } else {
            quote(row, target);
        }
        row.append(",\"targetLine\":").append(targetLine)
           .append(",\"callerLine\":").append(callerLine).append("}\n");
        try {
            out.write(row.toString());
        } catch (IOException e) {
            throw new RuntimeException(e);
        }
    }

    /** A JSON string, escaped for the few characters a path or a name can hold. */
    private static void quote(StringBuilder into, String text) {
        into.append('"');
        for (int i = 0; i < text.length(); i++) {
            char c = text.charAt(i);
            if (c == '"' || c == '\\') {
                into.append('\\').append(c);
            } else if (c < 0x20) {
                into.append(String.format("\\u%04x", (int) c));
            } else {
                into.append(c);
            }
        }
        into.append('"');
    }
}
