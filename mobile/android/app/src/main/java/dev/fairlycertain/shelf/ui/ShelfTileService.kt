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
            tile.state = if (config != null) Tile.STATE_INACTIVE else Tile.STATE_UNAVAILABLE
            tile.subtitle = config?.deviceName?.takeIf { it.isNotBlank() }
            tile.updateTile()
        }
    }

    override fun onStopListening() {
        tileScope?.cancel()
        tileScope = null
        super.onStopListening()
    }

    override fun onClick() {
        super.onClick()
        if (isLocked) {
            unlockAndRun { launchTileCapture() }
        } else {
            launchTileCapture()
        }
    }

    @SuppressLint("StartActivityAndCollapseDeprecated")
    private fun launchTileCapture() {
        val intent = Intent(this, TileCaptureActivity::class.java).apply {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            val pendingIntent = PendingIntent.getActivity(
                this,
                TILE_REQUEST_CODE,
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
        private const val TILE_REQUEST_CODE = 1001
    }
}
