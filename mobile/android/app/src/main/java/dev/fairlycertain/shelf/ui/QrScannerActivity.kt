package dev.fairlycertain.shelf.ui

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Bundle
import android.os.SystemClock
import android.provider.Settings
import android.util.Size
import android.view.HapticFeedbackConstants
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.Camera
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.core.UseCase
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.FlashOff
import androidx.compose.material.icons.rounded.FlashOn
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size as ComposeSize
import androidx.compose.ui.graphics.BlendMode
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.CompositingStrategy
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.common.HybridBinarizer
import com.google.zxing.qrcode.QRCodeReader
import dev.fairlycertain.shelf.BuildConfig
import dev.fairlycertain.shelf.R
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import java.util.EnumMap
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

class QrScannerActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
        )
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
                    onPasteRequested = {
                        setResult(
                            RESULT_CANCELED,
                            Intent().putExtra(EXTRA_PASTE_REQUESTED, true),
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
        const val EXTRA_PASTE_REQUESTED = "dev.fairlycertain.shelf.extra.PASTE_REQUESTED"
        internal const val ANALYSIS_INTERVAL_MS = 100L
    }
}

@Composable
private fun QrScannerScreen(
    onQrScanned: (String) -> Unit,
    onPasteRequested: () -> Unit,
    onCancel: () -> Unit,
) {
    val context = LocalContext.current
    val activity = context as? ComponentActivity
    val lifecycleOwner = LocalLifecycleOwner.current
    val view = LocalView.current
    val scope = rememberCoroutineScope()

    var hasCameraPermission by remember {
        mutableStateOf(
            ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) ==
                PackageManager.PERMISSION_GRANTED,
        )
    }
    var permissionRequested by rememberSaveable { mutableStateOf(false) }
    var torchEnabled by rememberSaveable { mutableStateOf(false) }
    var hasFlashUnit by remember { mutableStateOf(false) }
    var cameraRef by remember { mutableStateOf<Camera?>(null) }
    var scanSucceeded by remember { mutableStateOf(false) }
    var invalidMessage by remember { mutableStateOf<String?>(null) }
    var cameraError by remember { mutableStateOf<String?>(null) }

    val permissionLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.RequestPermission(),
    ) { granted ->
        hasCameraPermission = granted
        permissionRequested = true
    }

    DisposableEffect(lifecycleOwner, context) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                hasCameraPermission = ContextCompat.checkSelfPermission(
                    context,
                    Manifest.permission.CAMERA,
                ) == PackageManager.PERMISSION_GRANTED
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    LaunchedEffect(Unit) {
        if (!hasCameraPermission && !permissionRequested) {
            permissionLauncher.launch(Manifest.permission.CAMERA)
        }
    }

    LaunchedEffect(invalidMessage) {
        if (invalidMessage != null) {
            delay(2_000L)
            invalidMessage = null
        }
    }

    LaunchedEffect(cameraRef, torchEnabled, hasFlashUnit) {
        if (hasFlashUnit) {
            runCatching { cameraRef?.cameraControl?.enableTorch(torchEnabled) }
        }
    }

    val permanentlyDenied = permissionRequested &&
        !hasCameraPermission &&
        activity != null &&
        !ActivityCompat.shouldShowRequestPermissionRationale(activity, Manifest.permission.CAMERA)

    Surface(
        modifier = Modifier.fillMaxSize(),
        color = if (hasCameraPermission) Color.Black else MaterialTheme.colorScheme.background,
    ) {
        if (!hasCameraPermission) {
            PermissionPromptView(
                body = stringResource(R.string.qr_permission_body),
                allowLabel = stringResource(
                    if (permanentlyDenied) {
                        R.string.camera_permission_open_settings
                    } else {
                        R.string.camera_permission_allow
                    },
                ),
                onAllow = {
                    if (permanentlyDenied) {
                        openAppSettings(context)
                    } else {
                        permissionLauncher.launch(Manifest.permission.CAMERA)
                    }
                },
                onCancel = onCancel,
            )
        } else {
            val invalidLabel = stringResource(R.string.qr_invalid)
            val defaultCameraError = stringResource(R.string.toast_camera_error)
            val frameBorderColor = if (scanSucceeded) {
                MaterialTheme.colorScheme.primary
            } else {
                Color.White
            }

            Box(modifier = Modifier.fillMaxSize()) {
                QrCameraPreview(
                    onCameraReady = { camera ->
                        cameraRef = camera
                        hasFlashUnit = camera?.cameraInfo?.hasFlashUnit() == true
                    },
                    onCodeDetected = { raw ->
                        val parsed = PairingDeepLink.resolvePairingInput(
                            raw = raw,
                            allowLoopbackHttp = BuildConfig.ALLOW_LOOPBACK_HTTP,
                        )
                        if (parsed.isSuccess) {
                            invalidMessage = null
                            scanSucceeded = true
                            view.performHapticFeedback(HapticFeedbackConstants.CONFIRM)
                            scope.launch {
                                delay(160L)
                                onQrScanned(raw)
                            }
                            true
                        } else {
                            invalidMessage = invalidLabel
                            false
                        }
                    },
                    onError = { msg ->
                        cameraRef = null
                        hasFlashUnit = false
                        cameraError = msg.ifBlank { defaultCameraError }
                    },
                )

                // 56% black scrim with punched-out centred viewfinder rounded rect.
                if (cameraError == null) {
                    Canvas(
                        modifier = Modifier
                            .fillMaxSize()
                            .graphicsLayer { compositingStrategy = CompositingStrategy.Offscreen },
                    ) {
                        drawRect(color = Color.Black.copy(alpha = 0.56f))
                        val frameSize = minOf(
                            264.dp.toPx(),
                            (size.width - 48.dp.toPx()).coerceAtLeast(120.dp.toPx()),
                            (size.height - 200.dp.toPx()).coerceAtLeast(120.dp.toPx()),
                        )
                        val left = (size.width - frameSize) / 2f
                        val top = (size.height - frameSize) / 2f
                        val radius = CornerRadius(24.dp.toPx(), 24.dp.toPx())
                        drawRoundRect(
                            color = Color.Transparent,
                            topLeft = Offset(left, top),
                            size = ComposeSize(frameSize, frameSize),
                            cornerRadius = radius,
                            blendMode = BlendMode.Clear,
                        )
                        drawRoundRect(
                            color = frameBorderColor,
                            topLeft = Offset(left, top),
                            size = ComposeSize(frameSize, frameSize),
                            cornerRadius = radius,
                            style = Stroke(width = 3.dp.toPx()),
                        )
                    }
                }

                // Top bar overlay: Close left, title centred, Torch right.
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .windowInsetsPadding(WindowInsets.safeDrawing)
                        .padding(horizontal = 12.dp, vertical = 12.dp)
                        .align(Alignment.TopCenter),
                ) {
                    IconButton(
                        onClick = onCancel,
                        modifier = Modifier
                            .align(Alignment.CenterStart)
                            .background(Color.Black.copy(alpha = 0.45f), CircleShape),
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.Close,
                            contentDescription = stringResource(R.string.action_cancel),
                            tint = Color.White,
                        )
                    }
                    Text(
                        text = stringResource(R.string.qr_title),
                        style = MaterialTheme.typography.titleMedium,
                        color = Color.White,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        textAlign = TextAlign.Center,
                        modifier = Modifier
                            .align(Alignment.Center)
                            .padding(horizontal = 56.dp),
                    )
                    if (hasFlashUnit && cameraError == null) {
                        IconButton(
                            onClick = { torchEnabled = !torchEnabled },
                            modifier = Modifier
                                .align(Alignment.CenterEnd)
                                .background(Color.Black.copy(alpha = 0.45f), CircleShape),
                        ) {
                            Icon(
                                imageVector = if (torchEnabled) {
                                    Icons.Rounded.FlashOn
                                } else {
                                    Icons.Rounded.FlashOff
                                },
                                contentDescription = stringResource(
                                    if (torchEnabled) R.string.qr_torch_on else R.string.qr_torch_off,
                                ),
                                tint = Color.White,
                            )
                        }
                    }
                }

                if (cameraError != null) {
                    CameraErrorOverlay(
                        message = cameraError.orEmpty(),
                        onCancel = onCancel,
                        modifier = Modifier.align(Alignment.Center),
                    )
                } else {
                    // Bottom hint, transient validation pill, and paste fallback.
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .align(Alignment.BottomCenter)
                            .windowInsetsPadding(WindowInsets.safeDrawing)
                            .padding(horizontal = 24.dp, vertical = 24.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(10.dp),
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
                        Surface(
                            color = Color.Black.copy(alpha = 0.55f),
                            shape = CircleShape,
                        ) {
                            TextButton(
                                onClick = onPasteRequested,
                                contentPadding = PaddingValues(horizontal = 18.dp, vertical = 10.dp),
                            ) {
                                Text(
                                    text = stringResource(R.string.qr_paste_instead),
                                    color = Color.White,
                                    style = MaterialTheme.typography.labelLarge,
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun QrCameraPreview(
    onCameraReady: (Camera?) -> Unit,
    onCodeDetected: (String) -> Boolean,
    onError: (String) -> Unit,
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val currentOnCameraReady by rememberUpdatedState(onCameraReady)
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
                val camera = provider.bindToLifecycle(
                    lifecycleOwner,
                    CameraSelector.DEFAULT_BACK_CAMERA,
                    preview,
                    analysis,
                )
                cameraProvider = provider
                boundUseCases = arrayOf(preview, analysis)
                currentOnCameraReady(camera)
            } catch (err: Throwable) {
                if (!disposed.get()) {
                    currentOnError(err.message.orEmpty())
                }
            }
        }
        providerFuture.addListener(listener, mainExecutor)

        onDispose {
            disposed.set(true)
            currentOnCameraReady(null)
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

internal fun openAppSettings(context: android.content.Context) {
    val intent = Intent(
        Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
        Uri.fromParts("package", context.packageName, null),
    ).apply {
        if (context !is ComponentActivity) {
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
    }
    runCatching { context.startActivity(intent) }
}

@Composable
internal fun PermissionPromptView(
    body: String,
    allowLabel: String = stringResource(R.string.camera_permission_allow),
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
            Text(allowLabel)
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
