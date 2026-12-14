package dev.hatchzip.app.ui

import androidx.compose.animation.core.Animatable
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.LinearEasing
import androidx.compose.animation.core.Spring
import androidx.compose.animation.core.animateFloat
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.infiniteRepeatable
import androidx.compose.animation.core.rememberInfiniteTransition
import androidx.compose.animation.core.spring
import androidx.compose.animation.core.tween
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.PathMeasure
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.rotate
import androidx.compose.ui.graphics.drawscope.translate
import androidx.compose.ui.graphics.drawscope.scale
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.launch
import kotlin.math.PI
import kotlin.math.cos
import kotlin.math.sin

/** Keep the amber zip recognisable even when the wallpaper changes. */
private val Amber = Color(0xFFFFC528)
private val Ink = Color(0xFF191C24)

@Composable
fun Crate(remaining: Float, modifier: Modifier = Modifier) {
    val shown by animateFloatAsState(remaining, spring(stiffness = Spring.StiffnessLow), label = "archive")
    Canvas(modifier) {
        val side = size.minDimension
        translate(center.x - side / 2, center.y - side / 2) {
            scale(side / 100f, side / 100f, Offset.Zero) {
                archive(shown)
            }
        }
    }
}

private fun DrawScope.tile(x: Float, y: Float, w: Float, h: Float, r: Float, color: Color) {
    drawRoundRect(color, Offset(x, y), Size(w, h), CornerRadius(r))
}

private fun DrawScope.archive(remaining: Float) {
    val top = 3f + 54f * (1f - remaining.coerceIn(0f, 1f))
    val sheet = Path().apply {
        moveTo(12f, top + 10)
        quadraticTo(12f, top, 22f, top)
        lineTo(64f, top)
        lineTo(88f, top + 24)
        lineTo(88f, 87f)
        quadraticTo(88f, 97f, 78f, 97f)
        lineTo(22f, 97f)
        quadraticTo(12f, 97f, 12f, 87f)
        close()
    }
    drawPath(sheet, Amber)
    drawPath(Path().apply {
        moveTo(64f, top)
        lineTo(64f, top + 17)
        quadraticTo(64f, top + 24, 71f, top + 24)
        lineTo(88f, top + 24)
        close()
    }, Color(0xFFFFEDAD))
    var y = top
    var left = true
    while (y < 65f) {
        tile(if (left) 32f else 40f, y, 8f, 6f, 1f, Ink)
        left = !left
        y += 6f
    }
    tile(29f, 69f, 22f, 20f, 6f, Ink)
    tile(35f, 78f, 10f, 5f, 2f, Amber)
}

private fun DrawScope.spark(x: Float, y: Float, radius: Float, color: Color) {
    val path = Path().apply {
        moveTo(x, y - radius)
        quadraticTo(x, y, x + radius, y)
        quadraticTo(x, y, x, y + radius)
        quadraticTo(x, y, x - radius, y)
        quadraticTo(x, y, x, y - radius)
        close()
    }
    drawPath(path, color)
}

@Composable
fun InPlaceHero(description: String, modifier: Modifier = Modifier) {
    val colors = MaterialTheme.colorScheme
    val rtl = LocalLayoutDirection.current == LayoutDirection.Rtl
    // Stop with one page in flight so the resting image explains the transfer.
    val still = LocalStill.current
    val phase = remember(still) { Animatable(if (still) 0.42f else 0f) }
    LaunchedEffect(phase) {
        if (!still) phase.animateTo(0.42f, tween(2100, easing = LinearEasing))
    }
    Canvas(modifier.height(204.dp).clearAndSetSemantics { contentDescription = description }) {
        val unit = minOf(size.width / 332f, size.height / 204f)
        val t = phase.value
        val p = FastOutSlowInEasing.transform(t / 0.78f)
        translate(center.x - 166 * unit, center.y - 102 * unit) {
            scale(unit, unit, Offset.Zero) {
                scale(if (rtl) -1f else 1f, 1f, Offset(166f, 102f)) {
                    spark(36f, 53f, 13f, colors.tertiary)
                    spark(290f, 58f, 10f, Amber)
                    spark(141f, 157f, 8f, colors.primary)
                    translate(36f, 57f + 12 * p) {
                        rotate(-12f, Offset(50f, 50f)) { archive(1f - 0.54f * p) }
                    }
                    // Sheets travel behind the front pocket and settle inside it.
                    rotate(7f, Offset(235f, 117f)) {
                        tile(173f, 77f, 57f, 45f, 10f, colors.onPrimaryContainer)
                        tile(173f, 88f, 119f, 78f, 12f, colors.onPrimaryContainer)
                        rotate(10f, Offset(246f, 108f)) {
                            tile(218f, 71f - 21 * p, 58f, 82f, 6f, colors.tertiaryContainer)
                            repeat(3) { tile(229f, 83f + it * 9 - 21 * p, 35f, 4f, 2f, colors.tertiary) }
                        }
                        repeat(2) { i ->
                            val u = ((t - i * 0.21f) / 0.39f).coerceIn(0f, 1f)
                            if (u > 0f && u < 1f) {
                                val x = 89 + 126 * u
                                val y = 111 - 80 * sin(PI * u).toFloat() + 23 * u
                                val s = sin(PI * u).toFloat()
                                rotate(-22 + 55 * u, Offset(x, y)) {
                                    scale(s, s, Offset(x, y)) {
                                        tile(x - 15, y - 19, 30f, 38f, 4f, colors.primaryContainer)
                                        repeat(3) { tile(x - 9, y - 10 + it * 6, 18f, 3f, 1f, colors.primary) }
                                    }
                                }
                            }
                        }
                        rotate(-12f, Offset(217f, 110f)) {
                            val y = 88 - 36 * p
                            tile(186f, y, 64f, 70f, 6f, Color.White)
                            tile(191f, y + 5, 54f, 45f, 3f, Color(0xFFADE5FF))
                            drawCircle(Amber, 7f, Offset(231f, y + 17))
                            drawPath(Path().apply {
                                moveTo(191f, y + 39)
                                lineTo(206f, y + 21)
                                lineTo(221f, y + 37)
                                lineTo(232f, y + 29)
                                lineTo(245f, y + 45)
                                lineTo(245f, y + 50)
                                lineTo(191f, y + 50)
                                close()
                            }, Color(0xFF007D69))
                        }
                        tile(173f, 108f, 119f, 60f, 12f, colors.primary)
                        tile(188f, 124f, 32f, 5f, 2.5f, colors.onPrimary)
                    }
                    val split = 8 + 146 * p
                    tile(60f, 189f, split, 7f, 4f, colors.primary)
                    tile(68f + split, 189f, 212 - split, 7f, 4f, Amber)
                }
            }
        }
    }
}

/**
 * A labelled bar: [fraction] of the track filled with [color], growing from
 * empty the first time it shows. Label and value read as one item.
 */
@Composable
fun SpaceBar(
    label: String,
    value: String,
    fraction: Float,
    color: Color,
    modifier: Modifier = Modifier,
    prominent: Boolean = false,
) {
    val still = LocalStill.current
    val shown = remember { Animatable(if (still) fraction else 0f) }
    LaunchedEffect(fraction) {
        if (still) shown.snapTo(fraction) else shown.animateTo(fraction.coerceIn(0f, 1f), spring(stiffness = Spring.StiffnessVeryLow))
    }
    Column(modifier.semantics(mergeDescendants = true) {}, verticalArrangement = Arrangement.spacedBy(6.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.size(10.dp).clip(CircleShape).background(color))
            Spacer(Modifier.width(8.dp))
            Text(label, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.weight(1f))
            val type = MaterialTheme.typography
            val style = if (prominent && LocalDensity.current.fontScale <= 1.3f) type.headlineSmall else type.titleSmall
            Text(value, style = style.tabular())
        }
        Box(
            Modifier.fillMaxWidth().height(12.dp).clip(CircleShape).background(MaterialTheme.colorScheme.surfaceContainerHighest),
        ) {
            Box(Modifier.fillMaxWidth(shown.value.coerceIn(0f, 1f)).fillMaxHeight().clip(CircleShape).background(color))
        }
    }
}

/** The moving edge follows the exact sweep. Pausing flattens the wave in place. */
@Composable
fun ProgressRing(
    fraction: Float,
    remaining: Float,
    moving: Boolean,
    color: Color,
    modifier: Modifier = Modifier,
    crateModifier: Modifier = Modifier,
) {
    val still = LocalStill.current
    val sweep by animateFloatAsState(fraction.coerceIn(0f, 1f), spring(stiffness = Spring.StiffnessLow), label = "sweep")
    val amplitude by animateFloatAsState(if (moving) 1f else 0f, label = "wave height")
    val phase = if (moving && !still) {
        rememberInfiniteTransition(label = "running").animateFloat(
            0f, 1f, infiniteRepeatable(tween(1700, easing = LinearEasing)), label = "wave",
        )
    } else null
    val track = MaterialTheme.colorScheme.surfaceContainerHighest
    Box(modifier, contentAlignment = Alignment.Center) {
        Canvas(Modifier.matchParentSize()) {
            val stroke = 10.dp.toPx()
            val radius = size.minDimension / 2 - stroke
            val arc = Stroke(stroke, cap = StrokeCap.Round)
            val progress = (if (still) fraction else sweep).coerceIn(0f, 1f)
            val gap = Math.toDegrees(((stroke + 5.dp.toPx()) / radius).toDouble()).toFloat()
            val rest = 360 * (1 - progress) - 2 * gap
            if (progress == 0f) {
                drawCircle(track, radius, style = arc)
            } else if (rest > 0f) {
                drawArc(track, -90 + progress * 360 + gap, rest, false,
                    Offset(stroke, stroke), Size(radius * 2, radius * 2), style = arc)
            }
            if (progress > 0f) {
                val path = Path()
                val shift = phase?.value ?: 0f
                val height = 3.dp.toPx() * amplitude
                val steps = (360 * progress).toInt().coerceAtLeast(1)
                for (i in 0..steps) {
                    val turn = progress * i / steps
                    val angle = 2 * PI * turn
                    val r = radius + height * sin(2 * PI * (turn * 14 - shift)).toFloat()
                    val x = center.x + r * sin(angle).toFloat()
                    val y = center.y - r * cos(angle).toFloat()
                    if (i == 0) path.moveTo(x, y) else path.lineTo(x, y)
                }
                drawPath(path, color, style = arc)
            }
        }
        Column(horizontalAlignment = Alignment.CenterHorizontally) {
            Crate(remaining, Modifier.size(48.dp).then(crateModifier))
            val type = MaterialTheme.typography
            val style = if (LocalDensity.current.fontScale > 1.3f) type.headlineSmall else type.displayMedium
            val locale = appLocale()
            val target = remember(fraction, locale) { formatPercent(fraction, locale) }
            // Only the actual reading belongs in the accessibility tree.
            Text(
                if (still || !moving) target else formatPercent(sweep, locale),
                style = style.tabular(),
                modifier = Modifier.clearAndSetSemantics { contentDescription = target },
            )
        }
    }
}

/** The finish: a seal pops in, a check mark draws itself, and a ring of dots bursts out once. */
@Composable
fun SuccessBadge(modifier: Modifier = Modifier) {
    val still = LocalStill.current
    val pop = remember { Animatable(if (still) 1f else 0.4f) }
    val check = remember { Animatable(if (still) 1f else 0f) }
    val burst = remember { Animatable(if (still) 1f else 0f) }
    LaunchedEffect(Unit) {
        if (still) return@LaunchedEffect
        launch { pop.animateTo(1f, spring(dampingRatio = 0.45f, stiffness = Spring.StiffnessMediumLow)) }
        launch { check.animateTo(1f, tween(480, delayMillis = 180, easing = FastOutSlowInEasing)) }
        launch { burst.animateTo(1f, tween(900, delayMillis = 120, easing = FastOutSlowInEasing)) }
    }
    val colors = MaterialTheme.colorScheme
    Canvas(modifier) {
        val r = size.minDimension * 0.32f
        // The burst: twelve dots flying out and fading.
        val b = burst.value
        if (b in 0.001f..0.999f) {
            for (i in 0 until 12) {
                val a = 2 * PI * i / 12 + PI / 12
                val d = r * (1.05f + 0.55f * b)
                val dot = listOf(colors.primary, colors.tertiary, colors.secondary)[i % 3]
                drawCircle(
                    dot.copy(alpha = 1f - b),
                    r * 0.07f * (1f - 0.4f * b),
                    Offset(center.x + d * cos(a).toFloat(), center.y + d * sin(a).toFloat()),
                )
            }
        }
        val seal = Path()
        for (i in 0..240) {
            val angle = 2 * PI * i / 240
            val radius = r * pop.value * (1.1f + 0.055f * cos(12 * angle).toFloat())
            val x = center.x + radius * cos(angle).toFloat()
            val y = center.y + radius * sin(angle).toFloat()
            if (i == 0) seal.moveTo(x, y) else seal.lineTo(x, y)
        }
        seal.close()
        drawPath(seal, colors.tertiaryContainer)
        spark(center.x - 1.4f * r, center.y - 0.65f * r, r * 0.23f, Amber)
        spark(center.x + 1.35f * r, center.y + 0.6f * r, r * 0.17f, colors.primary)
        val c = check.value
        if (c > 0f) {
            val s = r * 2
            val o = Offset(center.x - r, center.y - r)
            val path = Path().apply {
                moveTo(o.x + s * 0.28f, o.y + s * 0.52f)
                lineTo(o.x + s * 0.44f, o.y + s * 0.67f)
                lineTo(o.x + s * 0.73f, o.y + s * 0.36f)
            }
            val measure = PathMeasure().apply { setPath(path, false) }
            val part = Path()
            measure.getSegment(0f, measure.length * c, part, true)
            drawPath(part, colors.onTertiaryContainer, style = Stroke(r * 0.16f, cap = StrokeCap.Round, join = androidx.compose.ui.graphics.StrokeJoin.Round))
        }
    }
}
