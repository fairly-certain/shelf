package dev.fairlycertain.shelf.ui

import android.Manifest
import android.content.pm.PackageManager
import android.os.Bundle
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageCapture
import androidx.camera.core.ImageCaptureException
import androidx.camera.core.Preview
import androidx.camera.core.UseCase
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.BorderStroke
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
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Close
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
import dev.fairlycertain.shelf.R
import dev.fairlycertain.shelf.ShelfApp
import dev.fairlycertain.shelf.data.ClipUploadWorker
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.io.File
import java.util.UUID
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

class SnapCameraActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        setContent {
            ShelfTheme {
                SnapCameraScreen(
                    onFinished = {
                        if (!isFinishing && !isDestroyed) {
                            finish()
                        }
                    },
                )
            }
        }
    }
}

@Composable
private fun SnapCameraScreen(
    onFinished: () -> Unit,
) {
    val context = LocalContext.current
    val app = context.applicationContext as ShelfApp
    val mainExecutor = remember(context) { ContextCompat.getMainExecutor(context) }
    val currentOnFinished by rememberUpdatedState(onFinished)

    var hasCameraPermission by remember {
        mutableStateOf(
            ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) ==
                PackageManager.PERMISSION_GRANTED,
        )
    }
    var permissionRequested by remember { mutableStateOf(false) }
    var isCapturing by remember { mutableStateOf(false) }
    var cameraError by remember { mutableStateOf<String?>(null) }
    var imageCapture by remember { mutableStateOf<ImageCapture?>(null) }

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

    val captureExecutor = remember { Executors.newSingleThreadExecutor() }
    val isDisposed = remember { AtomicBoolean(false) }
    DisposableEffect(Unit) {
        onDispose {
            isDisposed.set(true)
            captureExecutor.shutdown()
        }
    }

    Surface(
        modifier = Modifier.fillMaxSize(),
        color = if (hasCameraPermission) Color.Black else MaterialTheme.colorScheme.background,
    ) {
        if (!hasCameraPermission) {
            PermissionPromptView(
                body = stringResource(R.string.snap_permission_body),
                onAllow = { permissionLauncher.launch(Manifest.permission.CAMERA) },
                onCancel = onFinished,
            )
        } else {
            val defaultCameraError = stringResource(R.string.toast_camera_error)
            Box(modifier = Modifier.fillMaxSize()) {
                SnapCameraPreview(
                    onCaptureReady = { capture ->
                        cameraError = null
                        imageCapture = capture
                    },
                    onError = { msg ->
                        imageCapture = null
                        cameraError = msg.ifBlank { defaultCameraError }
                    },
                )

                // Top header
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .windowInsetsPadding(WindowInsets.safeDrawing)
                        .padding(horizontal = 16.dp, vertical = 12.dp)
                        .align(Alignment.TopCenter),
                ) {
                    Text(
                        text = stringResource(R.string.snap_title),
                        style = MaterialTheme.typography.titleMedium,
                        color = Color.White,
                        modifier = Modifier.align(Alignment.CenterStart),
                    )
                    IconButton(
                        onClick = onFinished,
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
                        onCancel = onFinished,
                        modifier = Modifier.align(Alignment.Center),
                    )
                }

                // Bottom controls
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .align(Alignment.BottomCenter)
                        .windowInsetsPadding(WindowInsets.safeDrawing)
                        .padding(horizontal = 24.dp, vertical = 28.dp),
                    horizontalArrangement = Arrangement.Center,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (isCapturing) {
                        Surface(
                            color = Color.Black.copy(alpha = 0.6f),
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
                    } else if (cameraError == null) {
                        Surface(
                            onClick = {
                                val capture = imageCapture ?: return@Surface
                                if (isCapturing) return@Surface
                                isCapturing = true
                                val rawFile = File(app.cacheDir, "snap_raw_${UUID.randomUUID()}.jpg")
                                val outputOptions = ImageCapture.OutputFileOptions.Builder(rawFile).build()
                                try {
                                    capture.takePicture(
                                        outputOptions,
                                        captureExecutor,
                                        object : ImageCapture.OnImageSavedCallback {
                                            override fun onImageSaved(outputFileResults: ImageCapture.OutputFileResults) {
                                                // Hand upload to appScope so rotating or pressing Back never drops it or leaks temp files.
                                                app.appScope.launch {
                                                    val toastRes = processAndUploadSnap(app, rawFile)
                                                    withContext(Dispatchers.Main) {
                                                        Toast.makeText(app, toastRes, Toast.LENGTH_SHORT).show()
                                                        if (!isDisposed.get()) {
                                                            currentOnFinished()
                                                        }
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
                            modifier = Modifier.size(76.dp),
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

@Composable
private fun SnapCameraPreview(
    onCaptureReady: (ImageCapture) -> Unit,
    onError: (String) -> Unit,
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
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
            val capture = ImageCapture.Builder()
                .setCaptureMode(ImageCapture.CAPTURE_MODE_MINIMIZE_LATENCY)
                .build()
            try {
                if (boundUseCases.isNotEmpty()) {
                    runCatching { provider.unbind(*boundUseCases) }
                    boundUseCases = emptyArray()
                }
                provider.bindToLifecycle(
                    lifecycleOwner,
                    CameraSelector.DEFAULT_BACK_CAMERA,
                    preview,
                    capture,
                )
                cameraProvider = provider
                boundUseCases = arrayOf(preview, capture)
                currentOnCaptureReady(capture)
            } catch (err: Throwable) {
                if (!disposed.get()) {
                    currentOnError(err.message.orEmpty())
                }
            }
        }
        providerFuture.addListener(listener, mainExecutor)

        onDispose {
            disposed.set(true)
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
