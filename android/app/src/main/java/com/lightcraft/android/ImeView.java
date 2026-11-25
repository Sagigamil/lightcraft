package com.lightcraft.android;

import android.content.Context;
import android.text.Editable;
import android.text.InputType;
import android.text.Selection;
import android.text.SpannableStringBuilder;
import android.view.KeyEvent;
import android.view.View;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;

import org.json.JSONException;
import org.json.JSONObject;

/**
 * The soft keyboard's target. NativeActivity's own view has no InputConnection, so keyboards fall
 * back to a dummy one that drops {@code deleteSurroundingText} (how Gboard and others usually
 * delete) and holds composing text back.
 *
 * <p>Everything the keyboard does is turned into a small event for Rust instead of a synthetic key
 * event: synthetic key events are dispatched to this view and never reach the native input queue on
 * some keyboards, which is why Backspace did nothing while typing worked. Rust feeds the event into
 * egui as text, Backspace/Delete and Enter, so every text field edits the same way regardless of
 * the keyboard.
 *
 * <p>The connection also keeps a model of the field: a run of placeholders as long as the text
 * before the caret (Rust sends the caret position). A keyboard that cannot see any text either
 * sends no delete at all or sends one with a count of zero, which needed several presses to remove
 * one character; with the model its Backspace and word-delete counts are right.
 */
final class ImeView extends View {
    /** Delivers one event to the activity's event queue (polled by Rust). */
    interface Emitter {
        void emit(String kind, String value);
    }

    /** Set by Rust: true only while an egui text field has keyboard focus. */
    private static volatile boolean wanted;

    private Emitter emitter;
    private volatile Connection connection;
    private volatile int modelCaret = -1;
    private volatile int modelSelStart = -1;
    private volatile int modelSelEnd = -1;

    static void setWanted(boolean value) { wanted = value; }

    void setEmitter(Emitter value) { emitter = value; }

    private void send(JSONObject event) {
        Emitter e = emitter;
        if (e != null) e.emit("ime", event.toString());
    }

    /** Rust's view of the focused field: where the caret and selection are (characters). */
    void setModel(int caret, int selStart, int selEnd) {
        modelCaret = caret;
        modelSelStart = selStart;
        modelSelEnd = selEnd;
        // The bridge calls arrive on a Rust worker thread; the buffer belongs to the IME thread.
        post(() -> {
            Connection c = connection;
            if (c != null) c.applyModel(caret, selStart, selEnd);
        });
    }

    ImeView(Context context) {
        super(context);
        setFocusable(true);
        setFocusableInTouchMode(true);
    }

    @Override public boolean onCheckIsTextEditor() { return wanted; }

    /** winit shows/hides the keyboard for the decor view; let this view serve it. */
    @Override public boolean checkInputConnectionProxy(View view) { return true; }

    @Override public InputConnection onCreateInputConnection(EditorInfo out) {
        if (!wanted) return null;
        // No suggestions: most keyboards then commit each key instead of composing whole words
        // (the text lives in Rust, the keyboard can't see it). Composing ones still work, see
        // setComposingText. Not a password variation: that would force a Latin layout.
        out.inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS;
        out.imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI | EditorInfo.IME_FLAG_NO_FULLSCREEN | EditorInfo.IME_ACTION_DONE;
        out.initialSelStart = 0;
        out.initialSelEnd = 0;
        Connection created = new Connection(this);
        connection = created;
        created.applyModel(modelCaret, modelSelStart, modelSelEnd);
        return created;
    }

    private static final class Connection extends BaseInputConnection {
        /** Code points of composing text already inserted (replaced on the next update). */
        private int composing = 0;

        /** Placeholders for the text before the caret: only its length matters to the keyboard. */
        private final SpannableStringBuilder buffer = new SpannableStringBuilder();

        private final ImeView view;

        Connection(ImeView view) { super(view, false); this.view = view; }

        @Override public Editable getEditable() { return buffer; }

        /** Match the field Rust reports: {@code caret} characters before the caret, no more. */
        void applyModel(int caret, int selStart, int selEnd) {
            if (caret < 0 || composing > 0) return;
            int length = buffer.length();
            if (caret < length) {
                buffer.delete(caret, length);
            } else {
                for (int i = length; i < caret; i++) buffer.append('x');
            }
            int a = Math.max(0, Math.min(Math.min(selStart, selEnd), caret));
            int b = Math.max(0, Math.min(Math.max(selStart, selEnd), caret));
            if (Selection.getSelectionStart(buffer) != a || Selection.getSelectionEnd(buffer) != b) {
                Selection.setSelection(buffer, a, b);
            }
        }

        private void send(int replace, int before, int after, String text, boolean enter) {
            JSONObject event = new JSONObject();
            try {
                if (replace > 0) event.put("replace", Math.min(replace, 4096));
                if (before > 0) event.put("before", Math.min(before, 4096));
                if (after > 0) event.put("after", Math.min(after, 4096));
                if (text != null && !text.isEmpty()) event.put("text", text);
                if (enter) event.put("enter", true);
            } catch (JSONException ignored) {
                return;
            }
            view.send(event);
        }

        /** Insert `text`, first removing the composition that is already in the field. */
        private void insert(String text) {
            int at = Selection.getSelectionStart(buffer);
            int end = Selection.getSelectionEnd(buffer);
            if (at < 0) {
                at = buffer.length();
                end = at;
            }
            int from = Math.max(0, at - composing);
            if (end < at) end = at;
            StringBuilder filled = new StringBuilder();
            for (int i = 0; i < (text == null ? 0 : text.length()); i++) filled.append('x');
            buffer.replace(from, end, filled);
            Selection.setSelection(buffer, from + filled.length());
            send(composing, 0, 0, text, false);
        }

        @Override public boolean commitText(CharSequence text, int newCursorPosition) {
            insert(text == null ? "" : text.toString());
            composing = 0;
            return true;
        }

        @Override public boolean setComposingText(CharSequence text, int newCursorPosition) {
            String value = text == null ? "" : text.toString();
            insert(value);
            composing = Character.codePointCount(value, 0, value.length());
            return true;
        }

        @Override public boolean finishComposingText() {
            composing = 0;
            return true;
        }

        @Override public boolean deleteSurroundingText(int before, int after) {
            // Some keyboards ask for 0/0 once they believe the field is empty (they cannot read the
            // text, which lives in Rust). The user did press Backspace, so delete one character.
            if (before <= 0 && after <= 0) before = 1;
            int at = Selection.getSelectionStart(buffer);
            int end = Selection.getSelectionEnd(buffer);
            if (at >= 0) {
                if (end < at) end = at;
                int from = Math.max(0, at - before);
                int to = Math.min(buffer.length(), end + after);
                if (from < to) buffer.delete(from, to);
                Selection.setSelection(buffer, from);
            }
            composing = 0;
            send(0, before, after, null, false);
            return true;
        }

        @Override public boolean deleteSurroundingTextInCodePoints(int before, int after) {
            return deleteSurroundingText(before, after);
        }

        /**
         * Keyboards that send key events (Backspace, Enter, or characters as {@code ACTION_MULTIPLE})
         * are handled here too: a synthetic key event dispatched to this plain view never reaches
         * the native input queue, so it is turned into the same event instead.
         */
        @Override public boolean sendKeyEvent(KeyEvent event) {
            if (event.getAction() == KeyEvent.ACTION_MULTIPLE) {
                String characters = event.getCharacters();
                if (characters != null && !characters.isEmpty()) {
                    insert(characters);
                    composing = 0;
                }
                return true;
            }
            if (event.getAction() == KeyEvent.ACTION_DOWN) {
                switch (event.getKeyCode()) {
                    case KeyEvent.KEYCODE_DEL:
                        return deleteSurroundingText(1, 0);
                    case KeyEvent.KEYCODE_FORWARD_DEL:
                        return deleteSurroundingText(0, 1);
                    case KeyEvent.KEYCODE_ENTER:
                    case KeyEvent.KEYCODE_NUMPAD_ENTER:
                        composing = 0;
                        send(0, 0, 0, null, true);
                        return true;
                    default:
                        int code = event.getUnicodeChar();
                        if (code != 0) {
                            insert(new String(Character.toChars(code)));
                            composing = 0;
                            return true;
                        }
                        break;
                }
            }
            return true;
        }

        @Override public boolean performEditorAction(int action) {
            composing = 0;
            send(0, 0, 0, null, true);
            return true;
        }
    }
}