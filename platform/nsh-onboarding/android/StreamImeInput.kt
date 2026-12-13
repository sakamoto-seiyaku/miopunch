package org.miocube.onboarding

import android.content.Context
import android.text.InputType
import android.view.Gravity
import android.view.KeyEvent
import android.view.View
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputConnectionWrapper
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.HorizontalScrollView
import android.widget.LinearLayout
import android.widget.TextView

internal class StreamKeys(private val send: (Int, Boolean) -> Unit) {
    private val held = mutableMapOf<Any, Int>()
    private val sticky = mutableMapOf<Int, Boolean>()
    private val labels = mutableMapOf<Int, TextView>()
    val busy get() = held.isNotEmpty()

    fun press(owner: Any, usage: Int) {
        if (owner in held) return
        if (usage !in held.values) send(usage, true)
        held[owner] = usage
    }

    fun lift(owner: Any) {
        val usage = held.remove(owner) ?: return
        if (usage !in held.values) send(usage, false)
        if (usage < 0xe0) sticky.filterValues { !it }.keys.toList().forEach { unlock(it) }
    }

    fun isHeld(usage: Int) = usage in held.values

    fun tap(usage: Int) {
        if (usage in held.values) return
        val owner = Any()
        press(owner, usage)
        lift(owner)
    }

    private fun unlock(usage: Int) {
        sticky.remove(usage)
        lift(usage)
        labels[usage]?.setTextColor(0xffffffff.toInt())
    }

    fun modifier(view: TextView, usage: Int) {
        labels[usage] = view
        when (sticky[usage]) {
            null -> {
                sticky[usage] = false
                press(usage, usage)
                view.setTextColor(0xff89e4da.toInt())
            }
            false -> {
                sticky[usage] = true
                view.setTextColor(0xffffce80.toInt())
            }
            true -> unlock(usage)
        }
    }

    fun reset() {
        sticky.keys.toList().forEach { unlock(it) }
        held.keys.toList().forEach { lift(it) }
    }
}

internal class StreamImeInput(
    context: Context,
    private val keys: StreamKeys,
    private val canType: () -> Boolean,
    private val commit: (ImeEdit) -> Boolean
) : EditText(context) {
    private val manager = context.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager
    var editing = false
        private set
    private var revision = 0

    init {
        inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE
        imeOptions = EditorInfo.IME_FLAG_NO_EXTRACT_UI or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING or
            EditorInfo.IME_ACTION_NONE
        importantForAutofill = View.IMPORTANT_FOR_AUTOFILL_NO_EXCLUDE_DESCENDANTS
        isSaveEnabled = false
        isCursorVisible = false
        alpha = 0f
        isFocusableInTouchMode = true
        setSingleLine(false)
    }

    fun show() {
        editing = true
        requestFocus()
        post {
            if (editing && hasWindowFocus() && hasFocus()) {
                manager.restartInput(this)
                manager.showSoftInput(this, InputMethodManager.SHOW_IMPLICIT)
            }
        }
    }

    fun hide() {
        if (!editing) return
        editing = false
        revision++
        text?.clear()
        manager.hideSoftInputFromWindow(windowToken, 0)
        clearFocus()
    }

    override fun onCreateInputConnection(outAttrs: EditorInfo): InputConnection? {
        val base = super.onCreateInputConnection(outAttrs) ?: return null
        val token = ++revision
        return object : InputConnectionWrapper(base, false) {
            private fun current() = token == revision && editing && hasFocus() && hasWindowFocus()
            private fun composing() = BaseInputConnection.getComposingSpanStart(editableText) >= 0

            override fun setComposingText(text: CharSequence?, newCursorPosition: Int): Boolean =
                current() && super.setComposingText(text, newCursorPosition)

            override fun setComposingText(
                text: CharSequence, newCursorPosition: Int, textAttribute: android.view.inputmethod.TextAttribute?
            ): Boolean = setComposingText(text, newCursorPosition)

            private fun submit(edit: ImeEdit?): Boolean {
                if (!current() || edit == null || !canType() || edit.taps.any(keys::isHeld)) return false
                return (edit.chunks.isEmpty() && edit.taps.isEmpty()) || commit(edit)
            }

            private fun complete(text: CharSequence?): Boolean {
                if (!submit(ImeEdit.commit(text))) return false
                super.finishComposingText()
                editableText.clear()
                return true
            }

            override fun finishComposingText(): Boolean {
                if (!current()) return false
                if (!composing()) return super.finishComposingText()
                return complete(editableText.toString())
            }

            override fun commitText(
                text: CharSequence, newCursorPosition: Int, textAttribute: android.view.inputmethod.TextAttribute?
            ): Boolean = commitText(text, newCursorPosition)

            override fun commitText(text: CharSequence?, newCursorPosition: Int): Boolean = complete(text)

            private fun delete(before: Int, after: Int) = submit(ImeEdit.delete(before, after))

            override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean =
                if (composing()) current() && super.deleteSurroundingText(beforeLength, afterLength)
                else delete(beforeLength, afterLength)

            override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean =
                if (composing()) current() && super.deleteSurroundingTextInCodePoints(beforeLength, afterLength)
                else delete(beforeLength, afterLength)

            override fun sendKeyEvent(event: KeyEvent): Boolean {
                if (!current()) return false
                if (composing()) return super.sendKeyEvent(event)
                val usage = hidUsage(event.keyCode)
                if (usage == 0) return super.sendKeyEvent(event)
                return when (event.action) {
                    KeyEvent.ACTION_DOWN -> submit(ImeEdit(emptyList(), listOf(usage)))
                    KeyEvent.ACTION_UP -> true
                    else -> false
                }
            }

            override fun performEditorAction(actionCode: Int): Boolean {
                if (!current() || !canType() || composing()) return false
                return submit(ImeEdit(emptyList(), listOf(0x28)))
            }
        }
    }

    fun toolbar(parent: FrameLayout, caps: StreamCaps, right: () -> Unit, sas: () -> Unit): View {
        val row = LinearLayout(context)
        fun add(label: String, action: TextView.() -> Unit) {
            row.addView(streamButton(context, label) { if (canType()) action() })
        }
        fun tap(label: String, usage: Int) = add(label) { keys.tap(usage) }
        fun mod(label: String, usage: Int) = add(label) { keys.modifier(this, usage) }
        if (caps.keyboard) {
            tap("Esc", 0x29)
            tap("Tab", 0x2b)
            mod("Ctrl", 0xe0)
            mod("Alt", 0xe2)
            mod("Shift", 0xe1)
            mod(if (caps.windows) "Win" else "Meta", 0xe3)
            tap("←", 0x50)
            tap("↑", 0x52)
            tap("↓", 0x51)
            tap("→", 0x4f)
            tap("Del", 0x4c)
        }
        if (caps.sas) add("Ctrl+Alt+Del") { sas() }
        if (caps.absolute || caps.relative) add("右键") { right() }
        if (caps.keyboard) {
            repeat(12) { tap("F${it + 1}", 0x3a + it) }
            tap("Home", 0x4a)
            tap("End", 0x4d)
            tap("PgUp", 0x4b)
            tap("PgDn", 0x4e)
        }
        return HorizontalScrollView(context).apply {
            visibility = GONE
            background = streamPanel(context)
            addView(row)
            parent.addView(this, FrameLayout.LayoutParams(-1, -2, Gravity.BOTTOM))
        }
    }
}
