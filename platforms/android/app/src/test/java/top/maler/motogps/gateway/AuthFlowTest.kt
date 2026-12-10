package top.maler.motogps.gateway

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class AuthFlowTest {
    @Test
    fun pkceChallengeMatchesRfc7636Vector() {
        val verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
        val expectedChallenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        assertEquals(expectedChallenge, AuthFlow.codeChallengeS256(verifier))

        val generated = AuthFlow.generateCodeVerifier()
        assertEquals(43, generated.length)
        assertTrue(generated.all { it.isLetterOrDigit() || it == '-' || it == '_' })
    }

    @Test
    fun buildGoogleStartUrlIncludesPkceAndAndroidPlatform() {
        val url = AuthFlow.buildGoogleStartUrl("https://moto.example.com/", "challenge123")
        assertTrue(url.startsWith("https://moto.example.com/v1/auth/google/start?"))
        assertTrue(url.contains("app_redirect=motogps%3A%2F%2Fauth%2Fcallback"))
        assertTrue(url.contains("code_challenge=challenge123"))
        assertTrue(url.contains("code_challenge_method=S256"))
        assertTrue(url.contains("platform=android"))
    }

    @Test
    fun parseCallbackUriExtractsTicketErrorsAndIgnoresForeignUris() {
        assertEquals(
            AuthCallbackResult.Ticket("tkt_abc123"),
            AuthFlow.parseCallbackUri("motogps://auth/callback?ticket=tkt_abc123"),
        )
        assertEquals(
            AuthCallbackResult.Failure("cancelled"),
            AuthFlow.parseCallbackUri("motogps://auth/callback?error=cancelled"),
        )
        assertEquals(
            AuthCallbackResult.Ignored,
            AuthFlow.parseCallbackUri("https://example.com/auth/callback?ticket=evil"),
        )
    }
}
