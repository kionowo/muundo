package dev.muundo;

/**
 * A refused or failed request.
 *
 * <p>{@code status} is the HTTP status ({@code 0} for a transport failure),
 * {@code reason} the server's stable machine code (or {@code null} when the
 * refusal carries none), and the message is the human sentence.
 */
public final class MuundoException extends Exception {

    /** An exception is serializable; this is the first and only form of it. */
    private static final long serialVersionUID = 1L;

    private final int status;
    private final String reason;

    /** Build an exception from a status, an optional stable code, and a message. */
    public MuundoException(int status, String reason, String message) {
        super(status + " " + (reason == null ? "error" : reason) + ": " + message);
        this.status = status;
        this.reason = reason;
    }

    /** The HTTP status, or {@code 0} for a transport failure. */
    public int status() {
        return status;
    }

    /** The server's stable machine code, or {@code null}. */
    public String reason() {
        return reason;
    }
}
