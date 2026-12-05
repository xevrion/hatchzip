package dev.hatchzip.probe;

import android.system.ErrnoException;

/**
 * One result line, in the same shape the native checks print: a flat JSON
 * object that starts with v, label, suite and check.
 */
final class Json {
    private final StringBuilder text = new StringBuilder("{\"v\":1");

    Json(String check) {
        str("label", "app").str("suite", "java").str("check", check);
    }

    private void key(String key) {
        text.append(',');
        quote(key);
        text.append(':');
    }

    private void quote(String value) {
        text.append('"');
        for (int i = 0; i < value.length(); i++) {
            char c = value.charAt(i);
            if (c == '"' || c == '\\') {
                text.append('\\').append(c);
            } else if (c == '\n') {
                text.append("\\n");
            } else if (c < 0x20) {
                text.append(String.format("\\u%04x", (int) c));
            } else {
                text.append(c);
            }
        }
        text.append('"');
    }

    Json str(String key, String value) {
        key(key);
        quote(value == null ? "" : value);
        return this;
    }

    Json num(String key, long value) {
        key(key);
        text.append(value);
        return this;
    }

    Json flag(String key, boolean value) {
        key(key);
        text.append(value);
        return this;
    }

    Json ok() {
        return flag("ok", true);
    }

    Json ok(boolean ok) {
        return flag("ok", ok);
    }

    Json fail(Throwable error) {
        flag("ok", false);
        Throwable cause = error;
        while (cause != null) {
            if (cause instanceof ErrnoException) {
                num("errno", ((ErrnoException) cause).errno);
                break;
            }
            cause = cause.getCause();
        }
        return str("err", error.getClass().getSimpleName() + ": " + error.getMessage());
    }

    Json skipped(String why) {
        return flag("ok", false).flag("skipped", true).str("why", why);
    }

    @Override
    public String toString() {
        return text + "}";
    }
}
