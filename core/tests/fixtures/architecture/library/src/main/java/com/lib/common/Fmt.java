package com.lib.common;

/** Formatting shared by every part of the library. */
public final class Fmt {
    private Fmt() {}

    public static String money(long cents) {
        return String.valueOf(cents / 100.0);
    }
}
