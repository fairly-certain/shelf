package dev.fairlycertain.shelf.ui

import android.annotation.SuppressLint
import android.app.PendingIntent
import android.content.Intent
import android.os.Build
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

class ShelfTileService : TileService() {
    private val serviceScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var tileScope: CoroutineScope? = null

    override fun onStartListening() {
        super.onStartListening()
        tileScope?.cancel()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
        tileScope = scope

        val app = applicationContext as? ShelfApp
        scope.launch {
            val config = app?.let {
                withContext(Dispatchers.IO) {
                    runCatching { it.credentialsStore.current() }.getOrNull()
                }
            }
            val tile = qsTile ?: return@launch
            tile.label = getString(R.string.tile_send_to_shelf)
            tile.state = Tile.STATE_INACTIVE
            tile.subtitle = if (config != null) {
                getString(R.string.tile_subtitle_clipboard)
            } else {
                getString(R.string.tile_subtitle_not_paired)
            }
            tile.updateTile()
        }
    }

    override fun onStopListening() {
        tileScope?.cancel()
        tileScope = null
        super.onStopListening()
    }

    override fun onDestroy() {
        tileScope?.cancel()
        tileScope = null
        serviceScope.cancel()
        super.onDestroy()
    }

    override fun onClick() {
        super.onClick()
        val app = applicationContext as? ShelfApp
        val launch: () -> Unit = {
            serviceScope.launch {
                val config = app?.let {
                    withContext(Dispatchers.IO) {
                        runCatching { it.credentialsStore.current() }.getOrNull()
                    }
                }
                if (config != null) {
                    launchActivityFromTile(TileCaptureActivity::class.java, TILE_REQUEST_CODE_CAPTURE)
                } else {
                    launchActivityFromTile(MainActivity::class.java, TILE_REQUEST_CODE_ONBOARDING)
                }
            }
        }
        if (isLocked) {
            unlockAndRun(launch)
        } else {
            launch()
        }
    }

    @SuppressLint("StartActivityAndCollapseDeprecated")
    private fun launchActivityFromTile(targetClass: Class<*>, requestCode: Int) {
        val intent = Intent(this, targetClass).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            val pendingIntent = PendingIntent.getActivity(
                this,
                requestCode,
                intent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
            startActivityAndCollapse(pendingIntent)
        } else {
            @Suppress("DEPRECATION")
            startActivityAndCollapse(intent)
        }
    }

    companion object {
        private const val TILE_REQUEST_CODE_CAPTURE = 1001
        private const val TILE_REQUEST_CODE_ONBOARDING = 1002
    }
}
