package dev.fairlycertain.shelf.ui

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Bundle
import android.os.SystemClock
import android.util.Size
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.core.UseCase
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import dev.fairlycertain.shelf.BuildConfig
import dev.fairlycertain.shelf.R
import java.util.EnumMap
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

class QrScannerActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        setContent {
            ShelfTheme {
                QrScannerScreen(
                    onQrScanned = { uri ->
                        setResult(
                            RESULT_OK,
                            Intent().putExtra(EXTRA_SCANNED_URI, uri),
                        )
                        finish()
                    },
                    onCancel = {
                        setResult(RESULT_CANCELED)
                        finish()
                    },
                )
            }
        }
    }

    companion object {
        const val EXTRA_SCANNED_URI = "dev.fairlycertain.shelf.extra.SCANNED_URI"
        internal const val ANALYSIS_INTERVAL_MS = 100L
    }
}

@Composable
private fun QrScannerScreen(
    onQrScanned: (String) -> Unit,
    onCancel: () -> Unit,
) {
    val context = LocalContext.current
    var hasCameraPermission by remember {
        mutableStateOf(
            ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) ==
                PackageManager.PERMISSION_GRANTED,
        )
    }
    var permissionRequested by remember { mutableStateOf(false) }
    var invalidMessage by remember { mutableStateOf<String?>(null) }
    var cameraError by remember { mutableStateOf<String?>(null) }

    val permissionLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.RequestPermission(),
    ) { granted ->
        hasCameraPermission = granted
        permissionRequested = true
    }

    LaunchedEffect(Unit) {
        if (!hasCameraPermission && !permissionRequested) {
            permissionLauncher.launch(Manifest.permission.CAMERA)
        }
    }

    Surface(
        modifier = Modifier.fillMaxSize(),
        color = if (hasCameraPermission) Color.Black else MaterialTheme.colorScheme.background,
    ) {
        if (!hasCameraPermission) {
            PermissionPromptView(
                body = stringResource(R.string.qr_permission_body),
                onAllow = { permissionLauncher.launch(Manifest.permission.CAMERA) },
                onCancel = onCancel,
            )
        } else {
            val invalidLabel = stringResource(R.string.qr_invalid)
            val defaultCameraError = stringResource(R.string.toast_camera_error)
            Box(modifier = Modifier.fillMaxSize()) {
                QrCameraPreview(
                    onCodeDetected = { raw ->
                        val parsed = PairingDeepLink.resolvePairingInput(
                            raw = raw,
                            allowLoopbackHttp = BuildConfig.ALLOW_LOOPBACK_HTTP,
                        )
                        if (parsed.isSuccess) {
                            invalidMessage = null
                            onQrScanned(raw)
                            true
                        } else {
                            invalidMessage = invalidLabel
                            false
                        }
                    },
                    onError = { msg ->
                        cameraError = msg.ifBlank { defaultCameraError }
                    },
                )

                // Top bar overlay
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .windowInsetsPadding(WindowInsets.safeDrawing)
                        .padding(horizontal = 16.dp, vertical = 12.dp)
                        .align(Alignment.TopCenter),
                ) {
                    Text(
                        text = stringResource(R.string.qr_title),
                        style = MaterialTheme.typography.titleMedium,
                        color = Color.White,
                        modifier = Modifier.align(Alignment.CenterStart),
                    )
                    IconButton(
                        onClick = onCancel,
                        modifier = Modifier
                            .align(Alignment.CenterEnd)
                            .background(Color.Black.copy(alpha = 0.45f), RoundedCornerShape(20.dp)),
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.Close,
                            contentDescription = stringResource(R.string.action_cancel),
                            tint = Color.White,
                        )
                    }
                }

                if (cameraError != null) {
                    CameraErrorOverlay(
                        message = cameraError.orEmpty(),
                        onCancel = onCancel,
                        modifier = Modifier.align(Alignment.Center),
                    )
                } else {
                    // Crisp square target frame
                    Box(
                        modifier = Modifier
                            .size(240.dp)
                            .align(Alignment.Center)
                            .border(
                                border = BorderStroke(2.dp, Color.White.copy(alpha = 0.85f)),
                                shape = RoundedCornerShape(16.dp),
                            ),
                    )
                }

                // Bottom hint / validation feedback
                if (cameraError == null) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .align(Alignment.BottomCenter)
                            .windowInsetsPadding(WindowInsets.safeDrawing)
                            .padding(horizontal = 24.dp, vertical = 28.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        if (invalidMessage != null) {
                            Surface(
                                color = MaterialTheme.colorScheme.errorContainer,
                                shape = RoundedCornerShape(10.dp),
                            ) {
                                Text(
                                    text = invalidMessage.orEmpty(),
                                    color = MaterialTheme.colorScheme.onErrorContainer,
                                    style = MaterialTheme.typography.bodySmall,
                                    modifier = Modifier.padding(horizontal = 14.dp, vertical = 8.dp),
                                )
                            }
                        }
                        Surface(
                            color = Color.Black.copy(alpha = 0.55f),
                            shape = RoundedCornerShape(10.dp),
                        ) {
                            Text(
                                text = stringResource(R.string.qr_hint),
                                color = Color.White,
                                style = MaterialTheme.typography.bodySmall,
                                textAlign = TextAlign.Center,
                                modifier = Modifier.padding(horizontal = 14.dp, vertical = 8.dp),
                            )
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun QrCameraPreview(
    onCodeDetected: (String) -> Boolean,
    onError: (String) -> Unit,
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val currentOnCodeDetected by rememberUpdatedState(onCodeDetected)
    val currentOnError by rememberUpdatedState(onError)
    val previewView = remember {
        PreviewView(context).apply {
            scaleType = PreviewView.ScaleType.FILL_CENTER
        }
    }
    val mainExecutor = remember(context) { ContextCompat.getMainExecutor(context) }
    val handled = remember { AtomicBoolean(false) }

    DisposableEffect(lifecycleOwner) {
        val disposed = AtomicBoolean(false)
        val analysisExecutor = Executors.newSingleThreadExecutor()
        var cameraProvider: ProcessCameraProvider? = null
        var analysisRef: ImageAnalysis? = null
        var boundUseCases: Array<UseCase> = emptyArray()

        val providerFuture = ProcessCameraProvider.getInstance(context)
        val listener = Runnable {
            if (disposed.get()) return@Runnable
            val provider = runCatching { providerFuture.get() }.getOrElse { err ->
                if (!disposed.get()) {
                    currentOnError(err.message.orEmpty())
                }
                return@Runnable
            }
            if (disposed.get()) return@Runnable

            val preview = Preview.Builder().build().apply {
                surfaceProvider = previewView.surfaceProvider
            }
            val resolutionSelector = ResolutionSelector.Builder()
                .setResolutionStrategy(
                    ResolutionStrategy(
                        Size(1280, 720),
                        ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER,
                    ),
                )
                .build()
            val analysis = ImageAnalysis.Builder()
                .setResolutionSelector(resolutionSelector)
                .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                .build()
            analysisRef = analysis

            val reader = QRCodeReader()
            val hints = EnumMap<DecodeHintType, Any>(DecodeHintType::class.java).apply {
                put(DecodeHintType.POSSIBLE_FORMATS, listOf(BarcodeFormat.QR_CODE))
                put(DecodeHintType.TRY_HARDER, true)
            }
            var lastAnalyzedMs = 0L
            var yBuffer = ByteArray(0)

            analysis.setAnalyzer(analysisExecutor) { image ->
                try {
                    if (disposed.get() || handled.get()) return@setAnalyzer
                    val now = SystemClock.elapsedRealtime()
                    if (now - lastAnalyzedMs < QrScannerActivity.ANALYSIS_INTERVAL_MS) return@setAnalyzer
                    lastAnalyzedMs = now

                    val decodedText = decodeQrFromImage(image, reader, hints) { size ->
                        if (yBuffer.size != size) {
                            yBuffer = ByteArray(size)
                        }
                        yBuffer
                    }
                    if (!decodedText.isNullOrBlank()) {
                        mainExecutor.execute {
                            if (disposed.get() || handled.get()) return@execute
                            if (currentOnCodeDetected(decodedText)) {
                                handled.set(true)
                            }
                        }
                    }
                } finally {
                    reader.reset()
                    image.close()
                }
            }

            try {
                if (boundUseCases.isNotEmpty()) {
                    runCatching { provider.unbind(*boundUseCases) }
                    boundUseCases = emptyArray()
                }
                provider.bindToLifecycle(
                    lifecycleOwner,
                    CameraSelector.DEFAULT_BACK_CAMERA,
                    preview,
                    analysis,
                )
                cameraProvider = provider
                boundUseCases = arrayOf(preview, analysis)
            } catch (err: Throwable) {
                if (!disposed.get()) {
                    currentOnError(err.message.orEmpty())
                }
            }
        }
        providerFuture.addListener(listener, mainExecutor)

        onDispose {
            disposed.set(true)
            runCatching { analysisRef?.clearAnalyzer() }
            val owned = boundUseCases
            boundUseCases = emptyArray()
            if (owned.isNotEmpty()) {
                runCatching { cameraProvider?.unbind(*owned) }
            }
            analysisExecutor.shutdown()
        }
    }

    AndroidView(
        factory = { previewView },
        modifier = Modifier.fillMaxSize(),
    )
}

private fun decodeQrFromImage(
    image: ImageProxy,
    reader: QRCodeReader,
    hints: Map<DecodeHintType, Any>,
    bufferProvider: (Int) -> ByteArray,
): String? {
    if (image.planes.isEmpty()) return null
    val yPlane = image.planes[0]
    val width = image.width
    val height = image.height
    val rowStride = yPlane.rowStride
    val pixelStride = yPlane.pixelStride
    val buffer = yPlane.buffer
    buffer.rewind()

    val yBytes = bufferProvider(width * height)
    if (pixelStride == 1 && rowStride == width) {
        buffer.get(yBytes, 0, minOf(yBytes.size, buffer.remaining()))
    } else {
        var outIndex = 0
        val limit = buffer.limit()
        for (row in 0 until height) {
            val rowStart = row * rowStride
            for (col in 0 until width) {
                val srcIndex = rowStart + col * pixelStride
                if (srcIndex >= limit) return null
                yBytes[outIndex++] = buffer.get(srcIndex)
            }
        }
    }

    val source = PlanarYUVLuminanceSource(
        yBytes,
        width,
        height,
        0,
        0,
        width,
        height,
        false,
    )
    val bitmap = BinaryBitmap(HybridBinarizer(source))
    return runCatching { reader.decode(bitmap, hints).text }.getOrNull()
}

@Composable
internal fun PermissionPromptView(
    body: String,
    onAllow: () -> Unit,
    onCancel: () -> Unit,
) {
    Column(
        modifier = Modifier
            .fillMaxSize()
            .windowInsetsPadding(WindowInsets.safeDrawing)
            .padding(horizontal = 28.dp),
        verticalArrangement = Arrangement.Center,
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Text(
            text = stringResource(R.string.camera_permission_title),
            style = MaterialTheme.typography.headlineSmall,
            textAlign = TextAlign.Center,
        )
        Spacer(modifier = Modifier.height(12.dp))
        Text(
            text = body,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = TextAlign.Center,
        )
        Spacer(modifier = Modifier.height(24.dp))
        Button(
            onClick = onAllow,
            modifier = Modifier.fillMaxWidth(),
        ) {
            Text(stringResource(R.string.camera_permission_allow))
        }
        Spacer(modifier = Modifier.height(10.dp))
        OutlinedButton(
            onClick = onCancel,
            modifier = Modifier.fillMaxWidth(),
        ) {
            Text(stringResource(R.string.action_cancel))
        }
    }
}
