package dev.fairlycertain.shelf.ui

import android.Manifest
import android.annotation.SuppressLint
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Matrix
import android.media.ExifInterface
import android.os.Bundle
import android.view.HapticFeedbackConstants
import android.view.MotionEvent
import android.view.View
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.Camera
import androidx.camera.core.CameraSelector
import androidx.camera.core.FocusMeteringAction
import androidx.camera.core.ImageCapture
import androidx.camera.core.ImageCaptureException
import androidx.camera.core.Preview
import androidx.camera.core.UseCase
import androidx.camera.core.UseCaseGroup
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.Send
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.FlashOff
import androidx.compose.material.icons.rounded.FlashOn
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ClipUploadWorker
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.io.File
import java.util.Collections
import java.util.UUID
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

internal object SnapUploadOwnership {
    private val claimedPaths = Collections.synchronizedSet(mutableSetOf<String>())

    fun claim(path: String): Boolean = claimedPaths.add(path)

    fun isClaimed(path: String): Boolean = claimedPaths.contains(path)

    fun release(path: String) {
        claimedPaths.remove(path)
    }
}

class SnapCameraActivity : ComponentActivity() {
    @Volatile
    private var activeCapturedFilePath: String? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        activeCapturedFilePath = savedInstanceState?.getString(KEY_ACTIVE_CAPTURED_FILE_PATH)
        val app = applicationContext as ShelfApp
        app.appScope.launch(Dispatchers.IO) {
            val cutoffMs = System.currentTimeMillis() - ABANDONED_SNAP_MAX_AGE_MS
            val files = app.cacheDir.listFiles { file ->
                file.isFile && file.name.startsWith("snap_raw_") && file.name.endsWith(".jpg")
            } ?: return@launch
            for (file in files) {
                val path = file.absolutePath
                if (file.lastModified() < cutoffMs &&
                    !SnapUploadOwnership.isClaimed(path) &&
                    path != activeCapturedFilePath
                ) {
                    runCatching { file.delete() }
                }
            }
        }
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.dark(android.graphics.Color.TRANSPARENT),
        )
        setContent {
            ShelfTheme {
                SnapCameraScreen(
                    onCapturedFileChanged = { path -> activeCapturedFilePath = path },
                    onFinished = {
                        if (!isFinishing && !isDestroyed) {
                            finish()
                        }
                    },
                )
            }
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        activeCapturedFilePath?.let { outState.putString(KEY_ACTIVE_CAPTURED_FILE_PATH, it) }
    }

    override fun onDestroy() {
        if (!isChangingConfigurations) {
            activeCapturedFilePath?.let { path ->
                if (!SnapUploadOwnership.isClaimed(path)) {
                    runCatching { File(path).delete() }
                }
            }
        }
        super.onDestroy()
    }

    private companion object {
        const val KEY_ACTIVE_CAPTURED_FILE_PATH = "active_captured_file_path"
        const val ABANDONED_SNAP_MAX_AGE_MS = 10L * 60L * 1000L
    }
}

@Composable
private fun SnapCameraScreen(
    onCapturedFileChanged: (String?) -> Unit,
    onFinished: () -> Unit,
) {
    val context = LocalContext.current
    val activity = context as? ComponentActivity
    val lifecycleOwner = LocalLifecycleOwner.current
    val view = LocalView.current
    val fontScale = LocalDensity.current.fontScale
    val app = context.applicationContext as ShelfApp
    val mainExecutor = remember(context) { ContextCompat.getMainExecutor(context) }
    val currentOnFinished by rememberUpdatedState(onFinished)

    var hasCameraPermission by remember {
        mutableStateOf(
            ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) ==
                PackageManager.PERMISSION_GRANTED,
        )
    }
    var permissionRequested by rememberSaveable { mutableStateOf(false) }
    var torchEnabled by rememberSaveable { mutableStateOf(false) }
    var capturedFilePath by rememberSaveable { mutableStateOf<String?>(null) }

    var hasFlashUnit by remember { mutableStateOf(false) }
    var cameraRef by remember { mutableStateOf<Camera?>(null) }
    var isCapturing by remember { mutableStateOf(false) }
    var isSending by remember { mutableStateOf(false) }
    var cameraError by remember { mutableStateOf<String?>(null) }
    var imageCapture by remember { mutableStateOf<ImageCapture?>(null) }
    var previewBitmap by remember { mutableStateOf<ImageBitmap?>(null) }

    val captureExecutor = remember { Executors.newSingleThreadExecutor() }
    val isDisposed = remember { AtomicBoolean(false) }

    SideEffect {
        onCapturedFileChanged(capturedFilePath)
    }

    DisposableEffect(Unit) {
        onDispose {
            isDisposed.set(true)
            captureExecutor.shutdown()
        }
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

    LaunchedEffect(cameraRef, torchEnabled, hasFlashUnit, capturedFilePath) {
        if (hasFlashUnit) {
            val enable = torchEnabled && capturedFilePath == null
            runCatching { cameraRef?.cameraControl?.enableTorch(enable) }
        }
    }

    // Decode oriented preview bitmap off the main thread for the frozen-frame review step.
    LaunchedEffect(capturedFilePath) {
        val path = capturedFilePath
        if (path == null) {
            if (!isSending) {
                previewBitmap = null
            }
            return@LaunchedEffect
        }
        val file = File(path)
        val decoded = withContext(Dispatchers.IO) {
            if (!file.exists()) null else decodeOrientedPreviewBitmap(file, MAX_REVIEW_PREVIEW_PX)
        }
        if (decoded != null) {
            previewBitmap = decoded.asImageBitmap()
        } else {
            runCatching { file.delete() }
            capturedFilePath = null
            isCapturing = false
            Toast.makeText(app, R.string.toast_share_failed, Toast.LENGTH_SHORT).show()
        }
    }

    val discardAndClose: () -> Unit = {
        capturedFilePath?.let { path ->
            runCatching { File(path).delete() }
        }
        capturedFilePath = null
        currentOnFinished()
    }

    val retakePhoto: () -> Unit = {
        if (!isSending) {
            capturedFilePath?.let { path ->
                runCatching { File(path).delete() }
            }
            capturedFilePath = null
            previewBitmap = null
            isCapturing = false
        }
    }

    BackHandler(enabled = capturedFilePath != null && !isSending) {
        retakePhoto()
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
                body = stringResource(R.string.snap_permission_body),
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
                onCancel = discardAndClose,
            )
        } else {
            val defaultCameraError = stringResource(R.string.toast_camera_error)
            val shutterLabel = stringResource(R.string.action_shutter)
            val inReview = capturedFilePath != null
            val showFrozenFrame = inReview || (isSending && previewBitmap != null)

            Box(modifier = Modifier.fillMaxSize()) {
                if (showFrozenFrame) {
                    val bitmap = previewBitmap
                    if (bitmap != null) {
                        Image(
                            bitmap = bitmap,
                            contentDescription = stringResource(R.string.snap_title),
                            contentScale = ContentScale.Fit,
                            modifier = Modifier
                                .fillMaxSize()
                                .background(Color.Black),
                        )
                    } else {
                        Box(
                            modifier = Modifier
                                .fillMaxSize()
                                .background(Color.Black),
                            contentAlignment = Alignment.Center,
                        ) {
                            CircularProgressIndicator(color = Color.White)
                        }
                    }
                } else {
                    SnapCameraPreview(
                        onCameraReady = { camera ->
                            cameraRef = camera
                            hasFlashUnit = camera?.cameraInfo?.hasFlashUnit() == true
                        },
                        onCaptureReady = { capture ->
                            cameraError = null
                            imageCapture = capture
                        },
                        onError = { msg ->
                            cameraRef = null
                            hasFlashUnit = false
                            imageCapture = null
                            cameraError = msg.ifBlank { defaultCameraError }
                        },
                    )
                }

                // Top header: Close left, centred title, Torch right (live preview only).
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .windowInsetsPadding(WindowInsets.safeDrawing)
                        .padding(horizontal = 12.dp, vertical = 12.dp)
                        .align(Alignment.TopCenter),
                ) {
                    IconButton(
                        onClick = { if (!isSending) discardAndClose() },
                        enabled = !isSending,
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
                    Surface(
                        color = Color.Black.copy(alpha = 0.45f),
                        shape = CircleShape,
                        modifier = Modifier
                            .align(Alignment.Center)
                            .padding(horizontal = 56.dp),
                    ) {
                        Text(
                            text = stringResource(R.string.snap_title),
                            style = MaterialTheme.typography.titleMedium,
                            color = Color.White,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            textAlign = TextAlign.Center,
                            modifier = Modifier.padding(horizontal = 14.dp, vertical = 6.dp),
                        )
                    }
                    if (!inReview && !isSending && hasFlashUnit && cameraError == null) {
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

                if (!showFrozenFrame && cameraError != null) {
                    CameraErrorOverlay(
                        message = cameraError.orEmpty(),
                        onCancel = discardAndClose,
                        modifier = Modifier.align(Alignment.Center),
                    )
                }

                // Bottom controls
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .align(Alignment.BottomCenter)
                        .windowInsetsPadding(WindowInsets.safeDrawing)
                        .padding(horizontal = 24.dp, vertical = 28.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    when {
                        isSending -> {
                            SendingStatusPill()
                        }
                        inReview -> {
                            val sendPhoto: () -> Unit = send@{
                                val path = capturedFilePath
                                if (path != null && !isSending) {
                                    if (!SnapUploadOwnership.claim(path)) return@send
                                    capturedFilePath = null
                                    onCapturedFileChanged(null)
                                    isSending = true
                                    val rawFile = File(path)
                                    // Hand upload to appScope so rotating or closing never drops it or leaks temp files.
                                    app.appScope.launch {
                                        val toastRes = try {
                                            processAndUploadSnap(app, rawFile)
                                        } finally {
                                            SnapUploadOwnership.release(path)
                                        }
                                        withContext(Dispatchers.Main) {
                                            Toast.makeText(app, toastRes, Toast.LENGTH_SHORT).show()
                                            if (!isDisposed.get()) {
                                                currentOnFinished()
                                            }
                                        }
                                    }
                                }
                            }
                            ReviewActionBar(
                                fontScale = fontScale,
                                onRetake = retakePhoto,
                                onSend = sendPhoto,
                            )
                        }
                        isCapturing -> {
                            Surface(
                                color = Color.Black.copy(alpha = 0.6f),
                                shape = CircleShape,
                            ) {
                                Box(modifier = Modifier.padding(18.dp)) {
                                    CircularProgressIndicator(
                                        modifier = Modifier.size(28.dp),
                                        color = Color.White,
                                        strokeWidth = 3.dp,
                                    )
                                }
                            }
                        }
                        cameraError == null -> {
                            Surface(
                                onClick = {
                                    val capture = imageCapture ?: return@Surface
                                    if (isCapturing) return@Surface
                                    view.performHapticFeedback(HapticFeedbackConstants.VIRTUAL_KEY)
                                    isCapturing = true
                                    val rawFile = File(app.cacheDir, "snap_raw_${UUID.randomUUID()}.jpg")
                                    val outputOptions = ImageCapture.OutputFileOptions.Builder(rawFile).build()
                                    try {
                                        capture.takePicture(
                                            outputOptions,
                                            captureExecutor,
                                            object : ImageCapture.OnImageSavedCallback {
                                                override fun onImageSaved(
                                                    outputFileResults: ImageCapture.OutputFileResults,
                                                ) {
                                                    mainExecutor.execute {
                                                        if (isDisposed.get()) {
                                                            runCatching { rawFile.delete() }
                                                        } else {
                                                            isCapturing = false
                                                            capturedFilePath = rawFile.absolutePath
                                                        }
                                                    }
                                                }

                                                override fun onError(exception: ImageCaptureException) {
                                                    runCatching { rawFile.delete() }
                                                    mainExecutor.execute {
                                                        if (!isDisposed.get()) {
                                                            isCapturing = false
                                                        }
                                                        Toast.makeText(
                                                            app,
                                                            R.string.toast_share_failed,
                                                            Toast.LENGTH_SHORT,
                                                        ).show()
                                                    }
                                                }
                                            },
                                        )
                                    } catch (_: Throwable) {
                                        runCatching { rawFile.delete() }
                                        isCapturing = false
                                        Toast.makeText(app, R.string.toast_share_failed, Toast.LENGTH_SHORT).show()
                                    }
                                },
                                shape = CircleShape,
                                color = Color.Transparent,
                                border = BorderStroke(4.dp, Color.White),
                                modifier = Modifier
                                    .size(76.dp)
                                    .semantics {
                                        contentDescription = shutterLabel
                                        role = Role.Button
                                    },
                            ) {
                                Box(
                                    modifier = Modifier
                                        .fillMaxSize()
                                        .padding(7.dp)
                                        .background(Color.White, CircleShape),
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
private fun SendingStatusPill() {
    Surface(
        color = Color.Black.copy(alpha = 0.65f),
        shape = RoundedCornerShape(24.dp),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 20.dp, vertical = 14.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            CircularProgressIndicator(
                modifier = Modifier.size(20.dp),
                color = Color.White,
                strokeWidth = 2.dp,
            )
            Text(
                text = stringResource(R.string.snap_capturing),
                color = Color.White,
                style = MaterialTheme.typography.labelLarge,
            )
        }
    }
}

@Composable
private fun ReviewActionBar(
    fontScale: Float,
    onRetake: () -> Unit,
    onSend: () -> Unit,
) {
    if (fontScale >= 1.6f) {
        Column(
            modifier = Modifier.fillMaxWidth(),
            verticalArrangement = Arrangement.spacedBy(10.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            SendPhotoButton(
                onClick = onSend,
                modifier = Modifier.fillMaxWidth(),
            )
            RetakePhotoButton(
                onClick = onRetake,
                modifier = Modifier.fillMaxWidth(),
            )
        }
    } else if (fontScale >= 1.3f) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(12.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            RetakePhotoButton(
                onClick = onRetake,
                modifier = Modifier.weight(1f),
            )
            SendPhotoButton(
                onClick = onSend,
                modifier = Modifier.weight(1f),
            )
        }
    } else {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(
                modifier = Modifier.weight(1f),
                contentAlignment = Alignment.CenterStart,
            ) {
                RetakePhotoButton(onClick = onRetake)
            }
            SendPhotoButton(onClick = onSend)
            Spacer(modifier = Modifier.weight(1f))
        }
    }
}

@Composable
private fun RetakePhotoButton(
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
) {
    OutlinedButton(
        onClick = onClick,
        shape = CircleShape,
        border = BorderStroke(1.dp, Color.White.copy(alpha = 0.7f)),
        colors = ButtonDefaults.outlinedButtonColors(
            containerColor = Color.Black.copy(alpha = 0.55f),
            contentColor = Color.White,
        ),
        modifier = modifier.heightIn(min = 52.dp),
    ) {
        Text(
            text = stringResource(R.string.snap_retake),
            style = MaterialTheme.typography.labelLarge,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun SendPhotoButton(
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Button(
        onClick = onClick,
        shape = CircleShape,
        modifier = modifier.heightIn(min = 52.dp),
    ) {
        Icon(
            imageVector = Icons.AutoMirrored.Rounded.Send,
            contentDescription = null,
            modifier = Modifier.size(18.dp),
        )
        Spacer(modifier = Modifier.width(8.dp))
        Text(
            text = stringResource(R.string.snap_send),
            style = MaterialTheme.typography.labelLarge,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

private fun decodeOrientedPreviewBitmap(sourceFile: File, maxDimension: Int): Bitmap? {
    val orientation = runCatching {
        ExifInterface(sourceFile.absolutePath)
            .getAttributeInt(ExifInterface.TAG_ORIENTATION, ExifInterface.ORIENTATION_NORMAL)
    }.getOrDefault(ExifInterface.ORIENTATION_NORMAL)

    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeFile(sourceFile.absolutePath, bounds)
    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null

    var sample = 1
    val longest = maxOf(bounds.outWidth, bounds.outHeight)
    while ((longest / sample) > maxDimension) {
        sample *= 2
    }

    val options = BitmapFactory.Options().apply { inSampleSize = sample }
    val decoded = BitmapFactory.decodeFile(sourceFile.absolutePath, options) ?: return null

    val matrix = Matrix()
    when (orientation) {
        ExifInterface.ORIENTATION_ROTATE_90 -> matrix.postRotate(90f)
        ExifInterface.ORIENTATION_ROTATE_180 -> matrix.postRotate(180f)
        ExifInterface.ORIENTATION_ROTATE_270 -> matrix.postRotate(270f)
        ExifInterface.ORIENTATION_FLIP_HORIZONTAL -> matrix.preScale(-1f, 1f)
        ExifInterface.ORIENTATION_FLIP_VERTICAL -> matrix.preScale(1f, -1f)
        ExifInterface.ORIENTATION_TRANSPOSE -> {
            matrix.postRotate(90f)
            matrix.preScale(-1f, 1f)
        }
        ExifInterface.ORIENTATION_TRANSVERSE -> {
            matrix.postRotate(270f)
            matrix.preScale(-1f, 1f)
        }
    }

    val oriented = if (!matrix.isIdentity) {
        runCatching {
            Bitmap.createBitmap(decoded, 0, 0, decoded.width, decoded.height, matrix, true)
        }.getOrDefault(decoded)
    } else {
        decoded
    }
    if (oriented !== decoded) {
        decoded.recycle()
    }

    val outLongest = maxOf(oriented.width, oriented.height)
    if (outLongest <= maxDimension) return oriented
    val scale = maxDimension.toFloat() / outLongest.toFloat()
    val scaled = Bitmap.createScaledBitmap(
        oriented,
        (oriented.width * scale).toInt().coerceAtLeast(1),
        (oriented.height * scale).toInt().coerceAtLeast(1),
        true,
    )
    if (scaled !== oriented) {
        oriented.recycle()
    }
    return scaled
}

private suspend fun processAndUploadSnap(app: ShelfApp, rawFile: File): Int = withContext(Dispatchers.IO) {
    try {
        val config = app.credentialsStore.current() ?: return@withContext R.string.toast_not_connected
        val prepared = ClipMediaHelper.compressJpegFile(
            sourceFile = rawFile,
            cacheDir = app.cacheDir,
        ).getOrElse {
            return@withContext R.string.toast_share_failed
        }

        val idempotencyKey = ClipMediaHelper.randomMediaKey("snap")
        val bytes = runCatching { prepared.file.readBytes() }.getOrNull()
        val uploadedNow = if (bytes != null) {
            withTimeoutOrNull(2_000L) {
                app.apiClient.postImageClip(
                    config = config,
                    bytes = bytes,
                    mime = prepared.mime,
                    filename = prepared.filename,
                    idempotencyKey = idempotencyKey,
                ).isSuccess
            } ?: false
        } else {
            false
        }

        if (uploadedNow) {
            runCatching { prepared.file.delete() }
            R.string.toast_photo_sent
        } else {
            ClipUploadWorker.enqueueImage(
                context = app,
                filePath = prepared.file.absolutePath,
                mime = prepared.mime,
                filename = prepared.filename,
                idempotencyKey = idempotencyKey,
                pairingId = config.pairingId,
            )
            R.string.toast_photo_queued
        }
    } finally {
        runCatching { rawFile.delete() }
    }
}

@SuppressLint("ClickableViewAccessibility")
@Composable
private fun SnapCameraPreview(
    onCameraReady: (Camera?) -> Unit,
    onCaptureReady: (ImageCapture) -> Unit,
    onError: (String) -> Unit,
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val currentOnCameraReady by rememberUpdatedState(onCameraReady)
    val currentOnCaptureReady by rememberUpdatedState(onCaptureReady)
    val currentOnError by rememberUpdatedState(onError)
    val previewView = remember {
        PreviewView(context).apply {
            scaleType = PreviewView.ScaleType.FILL_CENTER
        }
    }
    val mainExecutor = remember(context) { ContextCompat.getMainExecutor(context) }

    DisposableEffect(lifecycleOwner) {
        val disposed = AtomicBoolean(false)
        var cameraProvider: ProcessCameraProvider? = null
        var boundUseCases: Array<UseCase> = emptyArray()
        var isBound = false
        var layoutListener: View.OnLayoutChangeListener? = null

        fun bindWithViewPort(provider: ProcessCameraProvider) {
            if (disposed.get()) return
            val preview = Preview.Builder().build().apply {
                surfaceProvider = previewView.surfaceProvider
            }
            val capture = ImageCapture.Builder()
                .setCaptureMode(ImageCapture.CAPTURE_MODE_MINIMIZE_LATENCY)
                .build()
            val groupBuilder = UseCaseGroup.Builder()
                .addUseCase(preview)
                .addUseCase(capture)
            previewView.viewPort?.let { groupBuilder.setViewPort(it) }

            try {
                if (boundUseCases.isNotEmpty()) {
                    runCatching { provider.unbind(*boundUseCases) }
                    boundUseCases = emptyArray()
                }
                val camera = provider.bindToLifecycle(
                    lifecycleOwner,
                    CameraSelector.DEFAULT_BACK_CAMERA,
                    groupBuilder.build(),
                )
                cameraProvider = provider
                boundUseCases = arrayOf(preview, capture)
                previewView.setOnTouchListener { v, event ->
                    if (event.action == MotionEvent.ACTION_UP) {
                        v.performClick()
                        val point = previewView.meteringPointFactory.createPoint(event.x, event.y)
                        val action = FocusMeteringAction.Builder(
                            point,
                            FocusMeteringAction.FLAG_AF or FocusMeteringAction.FLAG_AE,
                        )
                            .setAutoCancelDuration(3, TimeUnit.SECONDS)
                            .build()
                        runCatching { camera.cameraControl.startFocusAndMetering(action) }
                    }
                    true
                }
                currentOnCameraReady(camera)
                currentOnCaptureReady(capture)
            } catch (err: Throwable) {
                if (!disposed.get()) {
                    currentOnError(err.message.orEmpty())
                }
            }
        }

        fun tryBind(provider: ProcessCameraProvider) {
            if (disposed.get() || isBound) return
            if (previewView.isAttachedToWindow &&
                previewView.width > 0 &&
                previewView.height > 0 &&
                previewView.viewPort != null
            ) {
                layoutListener?.let { previewView.removeOnLayoutChangeListener(it) }
                layoutListener = null
                isBound = true
                bindWithViewPort(provider)
            }
        }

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

            val onLayout = View.OnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
                tryBind(provider)
            }
            layoutListener = onLayout
            previewView.addOnLayoutChangeListener(onLayout)
            tryBind(provider)
        }
        providerFuture.addListener(listener, mainExecutor)

        onDispose {
            disposed.set(true)
            layoutListener?.let { previewView.removeOnLayoutChangeListener(it) }
            layoutListener = null
            previewView.setOnTouchListener(null)
            currentOnCameraReady(null)
            val owned = boundUseCases
            boundUseCases = emptyArray()
            if (owned.isNotEmpty()) {
                runCatching { cameraProvider?.unbind(*owned) }
            }
        }
    }

    AndroidView(
        factory = { previewView },
        modifier = Modifier.fillMaxSize(),
    )
}

@Composable
internal fun CameraErrorOverlay(
    message: String,
    onCancel: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Surface(
        color = MaterialTheme.colorScheme.surface,
        shape = RoundedCornerShape(14.dp),
        modifier = modifier.padding(horizontal = 28.dp),
    ) {
        Column(
            modifier = Modifier.padding(20.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text(
                text = stringResource(R.string.toast_camera_error),
                style = MaterialTheme.typography.titleMedium,
                textAlign = TextAlign.Center,
            )
            if (message.isNotBlank()) {
                Spacer(modifier = Modifier.height(8.dp))
                Text(
                    text = message,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    textAlign = TextAlign.Center,
                )
            }
            Spacer(modifier = Modifier.height(16.dp))
            OutlinedButton(onClick = onCancel) {
                Text(stringResource(R.string.action_cancel))
            }
        }
    }
}

private const val MAX_REVIEW_PREVIEW_PX = 1600
