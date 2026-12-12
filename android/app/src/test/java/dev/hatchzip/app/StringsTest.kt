package dev.hatchzip.app

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element

/**
 * Every translation has every string of values/strings.xml, nothing else, the
 * same placeholders, and the plural forms its language needs.
 */
class StringsTest {
    private val res = File("src/main/res")

    /** The plural forms Android (CLDR) asks for in each language. */
    private val pluralForms = mapOf(
        "es" to setOf("one", "many", "other"),
        "hi" to setOf("one", "other"),
        "ru" to setOf("one", "few", "many", "other"),
        "sv" to setOf("one", "other"),
        "tr" to setOf("one", "other"),
        "zh-rCN" to setOf("other"),
    )

    private sealed interface Entry {
        data class Text(val value: String) : Entry
        data class Plural(val items: Map<String, String>) : Entry
    }

    /** Every string of [dir]: strings.xml and errors.xml. */
    private fun read(dir: String): Map<String, Entry> {
        val out = linkedMapOf<String, Entry>()
        for (file in listOf("strings.xml", "errors.xml")) read(File(res, "$dir/$file"), out)
        return out
    }

    private fun read(file: File, out: MutableMap<String, Entry>) {
        val doc = DocumentBuilderFactory.newInstance().newDocumentBuilder().parse(file)
        val nodes = doc.documentElement.childNodes
        for (i in 0 until nodes.length) {
            val e = nodes.item(i) as? Element ?: continue
            if (e.getAttribute("translatable") == "false") continue
            val name = e.getAttribute("name")
            out[name] = when (e.tagName) {
                "string" -> Entry.Text(e.textContent)
                "plurals" -> {
                    val items = e.getElementsByTagName("item")
                    Entry.Plural((0 until items.length).associate {
                        val item = items.item(it) as Element
                        item.getAttribute("quantity") to item.textContent
                    })
                }
                else -> error("$file: unexpected <${e.tagName}>")
            }
        }
    }

    private val placeholder = Regex("%(\\d+\\$)?[sd]")

    private fun placeholders(text: String) = placeholder.findAll(text).map { it.value }.toSet()

    @Test
    fun theTranslatedLanguagesAreTheOnesListed() {
        val dirs = res.listFiles { f -> f.isDirectory && File(f, "strings.xml").exists() }!!.map { it.name }.toSet()
        assertEquals(pluralForms.keys.map { "values-$it" }.toSet() + "values", dirs)
    }

    @Test
    fun everyLocaleHasEveryKeyWithTheSamePlaceholders() {
        val english = read("values")
        val problems = mutableListOf<String>()
        for ((locale, forms) in pluralForms) {
            val translated = read("values-$locale")
            (english.keys - translated.keys).forEach { problems += "$locale: missing $it" }
            (translated.keys - english.keys).forEach { problems += "$locale: $it is not in values/strings.xml" }
            for ((key, source) in english) {
                val target = translated[key] ?: continue
                when (source) {
                    is Entry.Text -> {
                        if (target !is Entry.Text) {
                            problems += "$locale: $key should be a <string>"
                            continue
                        }
                        if (target.value.isBlank()) problems += "$locale: $key is empty"
                        if (placeholders(target.value) != placeholders(source.value)) {
                            problems += "$locale: $key has ${placeholders(target.value)}, not ${placeholders(source.value)}"
                        }
                    }
                    is Entry.Plural -> {
                        if (target !is Entry.Plural) {
                            problems += "$locale: $key should be <plurals>"
                            continue
                        }
                        if (target.items.keys != forms) problems += "$locale: $key has forms ${target.items.keys}, not $forms"
                        val wanted = placeholders(source.items.getValue("other"))
                        for ((form, text) in target.items) {
                            if (placeholders(text) != wanted) problems += "$locale: $key/$form has ${placeholders(text)}, not $wanted"
                        }
                    }
                }
            }
        }
        assertTrue(problems.joinToString("\n"), problems.isEmpty())
    }

    /**
     * Since the output folder can be chosen and in place covers any folder
     * of the phone's storage, texts about where files are left don't say
     * Download.
     */
    @Test
    fun whereFilesAreLeftIsNotAssumedToBeDownload() {
        val keys = listOf("forget_text", "run_emptied_left", "home_finished_while_closed")
        val problems = (pluralForms.keys.map { "values-$it" } + "values").flatMap { dir ->
            val texts = read(dir)
            keys.filter { (texts[it] as? Entry.Text)?.value?.contains("Download") != false }.map { "$dir: $it" }
        }
        assertTrue(problems.joinToString("\n"), problems.isEmpty())
    }
}
