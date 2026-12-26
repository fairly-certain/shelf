package dev.fairlycertain.shelf.data

import android.content.Context
import android.util.Log
import androidx.datastore.core.CorruptionException
import androidx.datastore.core.DataStore
import androidx.datastore.core.DataStoreFactory
import androidx.datastore.core.Serializer
import androidx.datastore.core.handlers.ReplaceFileCorruptionHandler
import com.google.crypto.tink.Aead
import com.google.crypto.tink.KeyTemplates
import com.google.crypto.tink.RegistryConfiguration
import com.google.crypto.tink.aead.AeadConfig
import com.google.crypto.tink.integration.android.AndroidKeysetManager
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.security.GeneralSecurityException
import java.security.KeyStore

class SecureCredentialsStore(context: Context) {
    private val appContext = context.applicationContext
    private val aeadLock = Any()

    @Volatile
    private var cachedAead: Aead? = null

    private fun getOrInitAead(): Aead {
        cachedAead?.let { return it }
        synchronized(aeadLock) {
            cachedAead?.let { return it }
            val aead = try {
                buildAead()
            } catch (e: Exception) {
                if (e !is GeneralSecurityException && e !is IOException) throw e
                Log.w(TAG, "Recovering from corrupted Tink keyset (${e.javaClass.simpleName})")
                resetKeysetAndStore()
                buildAead()
            }
            cachedAead = aead
            return aead
        }
    }

    private fun buildAead(): Aead {
        AeadConfig.register()
        val keysetManager = AndroidKeysetManager.Builder()
            .withSharedPref(appContext, KEYSET_NAME, PREF_FILE_NAME)
            .withKeyTemplate(KeyTemplates.get("AES256_GCM"))
            .withMasterKeyUri(MASTER_KEY_URI)
            .build()
        if (!keysetManager.isUsingKeystore) {
            Log.w(TAG, "Tink keyset is not backed by Android Keystore")
        }
        return keysetManager.keysetHandle.getPrimitive(RegistryConfiguration.get(), Aead::class.java)
    }

    private fun resetKeysetAndStore() {
        runCatching {
            appContext.getSharedPreferences(PREF_FILE_NAME, Context.MODE_PRIVATE)
                .edit()
                .clear()
                .commit()
        }
        runCatching {
            val file = appContext.noBackupFilesDir.resolve(STORE_FILE_NAME)
            if (file.exists()) {
                file.delete()
            }
        }
        runCatching {
            val keyStore = KeyStore.getInstance(ANDROID_KEYSTORE)
            keyStore.load(null)
            if (keyStore.containsAlias(MASTER_KEY_ALIAS)) {
                keyStore.deleteEntry(MASTER_KEY_ALIAS)
            }
        }
        cachedAead = null
    }

    private fun resetKeysetOnly() {
        synchronized(aeadLock) {
            runCatching {
                appContext.getSharedPreferences(PREF_FILE_NAME, Context.MODE_PRIVATE)
                    .edit()
                    .clear()
                    .commit()
            }
            runCatching {
                val keyStore = KeyStore.getInstance(ANDROID_KEYSTORE)
                keyStore.load(null)
                if (keyStore.containsAlias(MASTER_KEY_ALIAS)) {
                    keyStore.deleteEntry(MASTER_KEY_ALIAS)
                }
            }
            cachedAead = null
        }
    }

    private val dataStore: DataStore<ByteArray> by lazy {
        DataStoreFactory.create(
            serializer = EncryptedBytesSerializer(
                aeadProvider = ::getOrInitAead,
                onDecryptCorrupted = ::resetKeysetOnly,
                onEncryptFailure = ::resetKeysetOnly,
            ),
            corruptionHandler = ReplaceFileCorruptionHandler { ByteArray(0) },
            produceFile = { appContext.noBackupFilesDir.resolve(STORE_FILE_NAME) },
        )
    }

    val configFlow: Flow<ShelfConfig?> = dataStore.data.map { bytes ->
        if (bytes.isEmpty()) {
            null
        } else {
            runCatching { ShelfJsonParser.parseConfig(bytes.toString(Charsets.UTF_8)) }.getOrNull()
        }
    }

    suspend fun current(): ShelfConfig? = configFlow.first()

    suspend fun save(config: ShelfConfig) {
        val encoded = ShelfJsonParser.encodeConfig(config).toByteArray(Charsets.UTF_8)
        dataStore.updateData { encoded }
    }

    suspend fun update(transform: (ShelfConfig) -> ShelfConfig) {
        dataStore.updateData { existing ->
            if (existing.isEmpty()) {
                existing
            } else {
                val parsed = runCatching {
                    ShelfJsonParser.parseConfig(existing.toString(Charsets.UTF_8))
                }.getOrNull() ?: return@updateData existing
                ShelfJsonParser.encodeConfig(transform(parsed)).toByteArray(Charsets.UTF_8)
            }
        }
    }

    suspend fun clear() {
        dataStore.updateData { ByteArray(0) }
    }

    private class EncryptedBytesSerializer(
        private val aeadProvider: () -> Aead,
        private val onDecryptCorrupted: () -> Unit,
        private val onEncryptFailure: () -> Unit,
    ) : Serializer<ByteArray> {
        override val defaultValue: ByteArray = ByteArray(0)

        override suspend fun readFrom(input: InputStream): ByteArray {
            val ciphertext = input.readBytes()
            if (ciphertext.isEmpty()) return ByteArray(0)
            return try {
                aeadProvider().decrypt(ciphertext, ASSOCIATED_DATA)
            } catch (e: GeneralSecurityException) {
                Log.w(TAG, "Stored config decryption failed (${e.javaClass.simpleName}); resetting keyset")
                onDecryptCorrupted()
                throw CorruptionException("Unable to decrypt stored Shelf config", e)
            } catch (e: IOException) {
                Log.w(TAG, "Stored config keyset read failed (${e.javaClass.simpleName}); resetting keyset")
                onDecryptCorrupted()
                throw CorruptionException("Unable to decrypt stored Shelf config", e)
            }
        }

        override suspend fun writeTo(t: ByteArray, output: OutputStream) {
            if (t.isEmpty()) {
                return
            }
            val ciphertext = try {
                aeadProvider().encrypt(t, ASSOCIATED_DATA)
            } catch (e: Exception) {
                if (e !is GeneralSecurityException && e !is IOException) throw e
                Log.w(TAG, "Encrypt failed (${e.javaClass.simpleName}); rebuilding keyset once")
                onEncryptFailure()
                aeadProvider().encrypt(t, ASSOCIATED_DATA)
            }
            output.write(ciphertext)
        }
    }

    companion object {
        private const val TAG = "SecureCredentialsStore"
        private const val KEYSET_NAME = "shelf_tink_keyset"
        private const val PREF_FILE_NAME = "shelf_tink_prefs"
        private const val ANDROID_KEYSTORE = "AndroidKeyStore"
        private const val MASTER_KEY_ALIAS = "shelf_master_key"
        private const val MASTER_KEY_URI = "android-keystore://$MASTER_KEY_ALIAS"
        private const val STORE_FILE_NAME = "shelf_config.enc"
        private val ASSOCIATED_DATA = "shelf.config.v1".toByteArray(Charsets.UTF_8)
    }
}
