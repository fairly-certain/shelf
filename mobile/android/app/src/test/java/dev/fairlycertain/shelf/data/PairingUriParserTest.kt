package dev.fairlycertain.shelf.data

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class PairingUriParserTest {

    @Test
    fun acceptsValidHttpsPairingUri() {
        val res = PairingUriParser.parsePairingInput(
            "https://shelf-host.example.ts.net:8445/#token=shf_abc123XYZ",
            allowLoopbackHttp = false,
        )
        assertTrue(res.isSuccess)
        val parsed = res.getOrThrow()
        assertEquals("https://shelf-host.example.ts.net:8445", parsed.baseUrl)
        assertEquals("shf_abc123XYZ", parsed.token)
    }

    @Test
    fun acceptsDebugLoopbackHttp() {
        val v4 = PairingUriParser.parsePairingInput(
            "http://127.0.0.1:47832/#token=shf_devtoken",
            allowLoopbackHttp = true,
        )
        assertTrue(v4.isSuccess)
        assertEquals("http://127.0.0.1:47832", v4.getOrThrow().baseUrl)

        val localhost = PairingUriParser.parsePairingInput(
            "http://localhost:47832/#token=shf_devtoken",
            allowLoopbackHttp = true,
        )
        assertTrue(localhost.isSuccess)
        assertEquals("http://localhost:47832", localhost.getOrThrow().baseUrl)
    }

    @Test
    fun rejectsLoopbackHttpInRelease() {
        assertTrue(
            PairingUriParser.parsePairingInput(
                "http://127.0.0.1:47832/#token=shf_devtoken",
                allowLoopbackHttp = false,
            ).isFailure,
        )
        assertTrue(
            PairingUriParser.parsePairingInput(
                "http://localhost:47832/#token=shf_devtoken",
                allowLoopbackHttp = false,
            ).isFailure,
        )
    }

    @Test
    fun rejectsNonLoopbackHttpEvenInDebug() {
        assertTrue(
            PairingUriParser.parsePairingInput(
                "http://192.168.1.10:47832/#token=shf_devtoken",
                allowLoopbackHttp = true,
            ).isFailure,
        )
    }

    @Test
    fun rejectsQueryStringToken() {
        assertTrue(
            PairingUriParser.parsePairingInput(
                "https://shelf.example.ts.net:8445/?token=shf_leaked",
                allowLoopbackHttp = true,
            ).isFailure,
        )
    }

    @Test
    fun rejectsMissingShfPrefixOrControlChars() {
        assertTrue(
            PairingUriParser.parsePairingInput(
                "https://shelf.example.ts.net:8445/#token=not_shelf_token",
                allowLoopbackHttp = true,
            ).isFailure,
        )
        assertTrue(
            PairingUriParser.parsePairingInput(
                "https://shelf.example.ts.net:8445/#token=shf_bad\nnewline",
                allowLoopbackHttp = true,
            ).isFailure,
        )
        assertTrue(
            PairingUriParser.parsePairingInput(
                "https://user:pass@shelf.example.ts.net:8445/#token=shf_ok",
                allowLoopbackHttp = true,
            ).isFailure,
        )
    }

    @Test
    fun rejectsUnpairedSurrogatesWithoutThrowing() {
        for (bad in listOf("\uD800", "\uDC00")) {
            val res = PairingUriParser.parsePairingInput(
                "https://shelf.example.ts.net:8445/#token=shf_$bad",
                allowLoopbackHttp = true,
            )
            assertTrue(res.isFailure)
            assertTrue(res.exceptionOrNull() is IllegalArgumentException)
            assertEquals(false, PairingUriParser.isLoopbackHost("127.0.0.1$bad"))
            assertEquals(false, PairingUriParser.isLoopbackUrl("http://127.0.0.1/$bad"))
        }
        assertEquals(true, PairingUriParser.isLoopbackHost("127.0.0.1"))
    }
}
