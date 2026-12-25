package com.lib.web;

/** SQL in the web layer. */
public class Users {
    public String count() {
        return "SELECT COUNT(*) FROM users";
    }
}
