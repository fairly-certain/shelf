package dev.fairlycertain.shelf.ui

import android.content.Context
import android.content.Intent
import androidx.core.content.pm.ShortcutInfoCompat
import androidx.core.content.pm.ShortcutManagerCompat
import androidx.core.graphics.drawable.IconCompat
import dev.fairlycertain.shelf.R

object DirectShareShortcuts {
    const val ID_SHELF = "shortcut_shelf"
    const val ID_HAND_TO_MAC = "shortcut_hand_to_mac"
    const val ID_SEND_TO_AGENT = "shortcut_send_to_agent"

    private const val SHARE_CATEGORY = "dev.fairlycertain.shelf.category.SHARE_TARGET"

    private val ALL_IDS = listOf(ID_SHELF, ID_HAND_TO_MAC, ID_SEND_TO_AGENT)

    fun publish(context: Context, handoffTarget: String = "MacBook") {
        val appContext = context.applicationContext
        val categories = setOf(SHARE_CATEGORY)
        val target = handoffTarget.trim().ifEmpty { "MacBook" }

        val shortcuts = listOf(
            buildShortcut(
                context = appContext,
                id = ID_SHELF,
                shortLabel = appContext.getString(R.string.shortcut_shelf_short),
                longLabel = appContext.getString(R.string.shortcut_shelf_long),
                iconRes = R.drawable.ic_shortcut_shelf,
                categories = categories,
                rank = 0,
            ),
            buildShortcut(
                context = appContext,
                id = ID_HAND_TO_MAC,
                shortLabel = appContext.getString(R.string.shortcut_target_short, target),
                longLabel = appContext.getString(R.string.shortcut_target_long, target),
                iconRes = R.drawable.ic_shortcut_mac,
                categories = categories,
                rank = 1,
            ),
            buildShortcut(
                context = appContext,
                id = ID_SEND_TO_AGENT,
                shortLabel = appContext.getString(R.string.shortcut_agent_short),
                longLabel = appContext.getString(R.string.shortcut_agent_long),
                iconRes = R.drawable.ic_shortcut_agent,
                categories = categories,
                rank = 2,
            ),
        )

        for (shortcut in shortcuts) {
            ShortcutManagerCompat.pushDynamicShortcut(appContext, shortcut)
        }
    }

    fun clear(context: Context) {
        ShortcutManagerCompat.removeDynamicShortcuts(context.applicationContext, ALL_IDS)
    }

    private fun buildShortcut(
        context: Context,
        id: String,
        shortLabel: String,
        longLabel: String,
        iconRes: Int,
        categories: Set<String>,
        rank: Int,
    ): ShortcutInfoCompat {
        val launchIntent = Intent(context, QuickCaptureActivity::class.java).apply {
            action = Intent.ACTION_SEND
            type = "text/plain"
            putExtra(Intent.EXTRA_SHORTCUT_ID, id)
        }
        return ShortcutInfoCompat.Builder(context, id)
            .setShortLabel(shortLabel)
            .setLongLabel(longLabel)
            .setIcon(IconCompat.createWithResource(context, iconRes))
            .setCategories(categories)
            .setLongLived(true)
            .setRank(rank)
            .setIntent(launchIntent)
            .build()
    }
}
