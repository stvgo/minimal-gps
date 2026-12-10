package top.maler.motogps.gateway

import java.net.URI
import java.net.URLDecoder
import java.net.URLEncoder
import java.nio.charset.StandardCharsets
import java.security.MessageDigest
import java.security.SecureRandom
import java.util.Base64

sealed class AuthCallbackResult {
    data class Ticket(val ticket: String) : AuthCallbackResult()
    data class Failure(val errorCode: String) : AuthCallbackResult()
    data object Ignored : AuthCallbackResult()
}

object AuthFlow {
    const val APP_REDIRECT_URI = "motogps://auth/callback"
    private val secureRandom = SecureRandom()

    fun generateCodeVerifier(): String {
        val bytes = ByteArray(32)
        secureRandom.nextBytes(bytes)
        return Base64.getUrlEncoder().withoutPadding().encodeToString(bytes)
    }

    fun codeChallengeS256(verifier: String): String {
        val digest = MessageDigest.getInstance("SHA-256")
            .digest(verifier.toByteArray(StandardCharsets.US_ASCII))
        return Base64.getUrlEncoder().withoutPadding().encodeToString(digest)
    }

    fun buildGoogleStartUrl(gatewayBaseUrl: String, codeChallenge: String): String {
        val root = GatewayConfiguration.endpoint(gatewayBaseUrl, "v1/auth/google/start")
        val params = listOf(
            "app_redirect" to APP_REDIRECT_URI,
            "code_challenge" to codeChallenge,
            "code_challenge_method" to "S256",
            "platform" to "android",
        ).joinToString("&") { (k, v) ->
            "${URLEncoder.encode(k, "UTF-8")}=${URLEncoder.encode(v, "UTF-8")}"
        }
        return "$root?$params"
    }

    fun parseCallbackUri(uriString: String?): AuthCallbackResult {
        if (uriString.isNullOrBlank()) return AuthCallbackResult.Ignored
        val uri = runCatching { URI(uriString.trim()) }.getOrNull() ?: return AuthCallbackResult.Ignored
        if (!uri.scheme.equals("motogps", ignoreCase = true) ||
            !uri.host.equals("auth", ignoreCase = true) ||
            !(uri.path ?: "").startsWith("/callback")
        ) {
            return AuthCallbackResult.Ignored
        }
        val query = uri.rawQuery.orEmpty()
        val params = query.split('&').mapNotNull { pair ->
            if (pair.isEmpty()) return@mapNotNull null
            val idx = pair.indexOf('=')
            val key = URLDecoder.decode(if (idx >= 0) pair.substring(0, idx) else pair, "UTF-8")
            val value = URLDecoder.decode(if (idx >= 0) pair.substring(idx + 1) else "", "UTF-8")
            key to value
        }.toMap()

        params["error"]?.takeIf { it.isNotBlank() }?.let { return AuthCallbackResult.Failure(it) }
        params["ticket"]?.takeIf { it.isNotBlank() }?.let { return AuthCallbackResult.Ticket(it) }
        return AuthCallbackResult.Failure("missing_ticket")
    }

    fun localizedErrorMessage(errorCode: String): String = when (errorCode) {
        "cancelled" -> "Inicio de sesión cancelado."
        "account_not_allowed" -> "Tu cuenta de Google no está autorizada en este servidor."
        "expired_state" -> "La sesión tardó demasiado. Intenta iniciar sesión nuevamente."
        "email_unverified" -> "Tu correo de Google no está verificado."
        else -> "No se pudo completar el inicio de sesión con Google ($errorCode)."
    }
}
