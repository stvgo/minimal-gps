package top.maler.motogps.app

import android.content.Context
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.edit
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.serialization.builtins.ListSerializer
import top.maler.motogps.BuildConfig
import top.maler.motogps.ble.BleCommandDisposition
import top.maler.motogps.ble.BleDeviceSnapshot
import top.maler.motogps.ble.Esp32BleCentral
import top.maler.motogps.core.BleGoldenCheck
import top.maler.motogps.core.NavCoreSnapshot
import top.maler.motogps.gateway.AuthCallbackResult
import top.maler.motogps.gateway.AuthFlow
import top.maler.motogps.gateway.GatewayClient
import top.maler.motogps.gateway.GatewayConfiguration
import top.maler.motogps.gateway.GatewayException
import top.maler.motogps.gateway.KeyValueStore
import top.maler.motogps.gateway.gatewayJson
import top.maler.motogps.location.AndroidNavigationLocationSource
import top.maler.motogps.location.SearchLocationBiasSource
import top.maler.motogps.location.SearchLocationStatus
import top.maler.motogps.map.SurroundingMapStore
import top.maler.motogps.media.MediaSessionController
import top.maler.motogps.model.CreateFavoriteRequest
import top.maler.motogps.model.FavoriteAddress
import top.maler.motogps.model.GCJ02Point
import top.maler.motogps.model.PlaceSearchResult
import top.maler.motogps.model.RouteRequest
import top.maler.motogps.model.UpdateFavoriteRequest
import top.maler.motogps.model.UserProfile
import top.maler.motogps.model.WGS84Point
import top.maler.motogps.nav.DemoNavigationLocationSource
import top.maler.motogps.nav.DemoNavigationRouteProvider
import top.maler.motogps.nav.DemoNavigationSession
import top.maler.motogps.nav.GatewayRouteProvider
import top.maler.motogps.nav.JinanDemoFixture
import top.maler.motogps.nav.PreviewSelectedRouteProvider
import top.maler.motogps.nav.RoutePreviewCandidate
import top.maler.motogps.nav.SharedNavigationRuntime
import top.maler.motogps.nav.formatDistance
import top.maler.motogps.nav.formatDuration
import top.maler.motogps.service.NavigationForegroundService

private class PreferencesStore(context: Context) : KeyValueStore {
    private val preferences = context.getSharedPreferences("moto_gps", Context.MODE_PRIVATE)
    override fun getString(key: String): String? = preferences.getString(key, null)
    override fun putString(key: String, value: String) {
        preferences.edit { putString(key, value) }
    }
    fun remove(key: String) = preferences.edit { remove(key) }
}

/**
 * Application-wide state: one destination → route → ride flow plus the round
 * screen link. It outlives activities so a ride continues with the screen off;
 * the foreground service only keeps the process alive. Port of AppModel.swift.
 * Main thread only.
 */
class AppModel(private val context: Context) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    private val preferences = PreferencesStore(context)

    var navigation by mutableStateOf(NavCoreSnapshot())
        private set
    var device by mutableStateOf(BleDeviceSnapshot())
        private set
    var navigationFailure by mutableStateOf<String?>(null)
        private set
    var isNavigationActive by mutableStateOf(false)
        private set
    var isDemoActive by mutableStateOf(false)
        private set

    var destinationQuery by mutableStateOf("")
        private set
    var placeResults by mutableStateOf<List<PlaceSearchResult>>(emptyList())
        private set
    var selectedPlace by mutableStateOf<PlaceSearchResult?>(null)
        private set
    var recentPlaces by mutableStateOf<List<PlaceSearchResult>>(emptyList())
        private set
    var isSearchingPlaces by mutableStateOf(false)
        private set
    var placeSearchFailure by mutableStateOf<String?>(null)
        private set
    var searchLocationStatus by mutableStateOf(SearchLocationStatus.PREPARING)
        private set
    var routePreviewCandidates by mutableStateOf<List<RoutePreviewCandidate>>(emptyList())
        private set
    var selectedRoutePreviewId by mutableStateOf<String?>(null)
        private set
    var routePreviewOrigin by mutableStateOf<WGS84Point?>(null)
        private set
    var isPlanningRoutePreview by mutableStateOf(false)
        private set
    var routePreviewFailure by mutableStateOf<String?>(null)
        private set
    var gatewayBaseUrl by mutableStateOf<String?>(null)
        private set
    var isUpdatingGateway by mutableStateOf(false)
        private set
    var hasMediaAccess by mutableStateOf(false)
        private set

    var currentUser by mutableStateOf<UserProfile?>(null)
        private set
    var authToken by mutableStateOf<String?>(null)
        private set
    var isAuthenticating by mutableStateOf(false)
        private set
    var authFailure by mutableStateOf<String?>(null)
        private set
    var favoriteAddresses by mutableStateOf<List<FavoriteAddress>>(emptyList())
        private set
    var isLoadingFavorites by mutableStateOf(false)
        private set
    var favoritesFailure by mutableStateOf<String?>(null)
        private set

    private val demoFixture: JinanDemoFixture by lazy {
        JinanDemoFixture.parse(context.assets.open(JinanDemoFixture.ASSET_NAME).bufferedReader().use { it.readText() })
    }
    private val goldenFixture: String? by lazy {
        runCatching { context.assets.open(BleGoldenCheck.ASSET_NAME).bufferedReader().use { it.readText() } }.getOrNull()
    }

    val bluetooth = Esp32BleCentral(context, scope, goldenFixture = if (BuildConfig.DEBUG) ({ goldenFixture }) else null)
    private val liveLocation = AndroidNavigationLocationSource(context)
    private val searchLocation = SearchLocationBiasSource(context)
    private val media = MediaSessionController(context)
    private var gatewayClient: GatewayClient? = null
    val surroundingMap: SurroundingMapStore
    private var runtime: SharedNavigationRuntime? = null
    private var placeSearchJob: Job? = null
    private var routePreviewJob: Job? = null
    private var routePreviewRequestId = 1L
    private var routePreviewGeneration = 0L
    private var started = false

    init {
        gatewayBaseUrl = GatewayConfiguration.resolvedUrl(preferences, BuildConfig.BUNDLED_GATEWAY_BASE_URL)
        gatewayClient = gatewayBaseUrl?.let { GatewayClient(it) { authToken } }
        surroundingMap = SurroundingMapStore(context, scope, gatewayBaseUrl)
        recentPlaces = loadRecentPlaces()
        loadSavedAuthAndFavorites()

        surroundingMap.onScene = { scene -> bluetooth.sendMapScene(scene.toBleInput()) }
        bluetooth.onSnapshotChange = { snapshot -> device = snapshot }
        bluetooth.onDeviceCommand = { command ->
            when (command.kind) {
                0 -> runtime?.let { if (it.selectDisplayPage(command.page)) BleCommandDisposition.ACCEPTED else BleCommandDisposition.UNSUPPORTED }
                    ?: BleCommandDisposition.INVALID_STATE
                in 16..19 -> media.handleDeviceCommand(command.kind)
                else -> BleCommandDisposition.UNSUPPORTED
            }
        }
        media.onStateChange = { state -> bluetooth.sendMediaState(state) }
        searchLocation.onLocationChange = { point ->
            val query = destinationQuery.trim()
            if (point != null && selectedPlace == null && query.length >= 2) {
                // A fresh fix may arrive after a nationwide request started;
                // replace it with a location-biased search.
                schedulePlaceSearch(query, delayMs = 0)
            }
            if (point != null && selectedPlace != null && isPlanningRoutePreview && routePreviewJob == null) {
                beginRoutePreviewRequestIfPossible()
            }
        }
        searchLocation.onStatusChange = { status ->
            searchLocationStatus = status
            if (isPlanningRoutePreview && routePreviewJob == null && searchLocation.latestPoint == null) {
                if (status == SearchLocationStatus.PERMISSION_DENIED) {
                    failRoutePreview("Se requiere permiso de ubicación para calcular la ruta")
                } else if (status == SearchLocationStatus.UNAVAILABLE) {
                    failRoutePreview("No se pudo obtener la ubicación GPS actual")
                }
            }
        }
    }

    /** Begins location, media and round-screen work once the UI is first shown. */
    fun start() {
        if (started) return
        started = true
        searchLocation.prepare()
        media.start()
        hasMediaAccess = media.hasAccess
        bluetooth.connect()
        if (authToken != null) {
            refreshSessionAndFavorites()
        }
    }

    /** Re-evaluates permissions after the user returns from a dialog or system settings. */
    fun onPermissionsChanged() {
        if (!started) return
        if (searchLocationStatus != SearchLocationStatus.AVAILABLE) searchLocation.prepare()
        media.refreshSessions()
        hasMediaAccess = media.hasAccess
        when (device.connection) {
            BleDeviceSnapshot.Connection.PermissionRequired,
            BleDeviceSnapshot.Connection.BluetoothUnavailable,
            -> bluetooth.connect()
            else -> Unit
        }
    }

    // ------------------------------------------------------------- derived state

    val isGatewayConfigured: Boolean get() = GatewayConfiguration.isValid(gatewayBaseUrl)
    val deviceReady: Boolean get() = device.isReady
    val isSignedIn: Boolean get() = authToken != null && currentUser != null

    /** Navigation can start before BLE is ready; the link resynchronizes on reconnect. */
    val canStartNavigation: Boolean
        get() = selectedPlace != null && selectedRoutePreview != null && !isPlanningRoutePreview

    val selectedRoutePreview: RoutePreviewCandidate?
        get() = routePreviewCandidates.firstOrNull { it.id == selectedRoutePreviewId }

    val mapDownloadRoute: List<GCJ02Point>
        get() = if (isNavigationActive) runtime?.activeRoutePolyline.orEmpty() else selectedRoutePreview?.route?.polyline.orEmpty()

    val hasRoutePreview: Boolean get() = routePreviewCandidates.isNotEmpty()

    val remainingDistanceText: String get() = formatDistance(navigation.remainingDistanceM)
    val remainingDurationText: String get() = formatDuration(navigation.remainingDurationS)

    val primaryActionTitle: String
        get() = when {
            isNavigationActive -> "Finalizar navegación"
            isPlanningRoutePreview -> "Calculando ruta..."
            selectedPlace == null -> "Elige un destino"
            selectedRoutePreview == null -> "Recalcular ruta"
            else -> "Iniciar navegación"
        }

    val activeDestinationName: String
        get() = if (isDemoActive) "Ruta de demostración" else selectedPlace?.name ?: "Destino"

    val phaseDetail: String
        get() {
            navigationFailure?.let { return it }
            if (isDemoActive && navigation.stateName == "navigating") {
                return if (deviceReady) "Ruta demo sincronizada · ${JinanDemoFixture.ROAD_ATTRIBUTION}"
                else "Ruta demo en ejecución · ${JinanDemoFixture.ROAD_ATTRIBUTION}"
            }
            return when (navigation.stateName) {
                "acquiring" -> "Buscando señal GPS..."
                "planning" -> "Calculando ruta y tráfico en tiempo real..."
                "navigating" -> if (deviceReady) "Navegación activa · Pantalla AMOLED sincronizada" else "Navegando · Sincronizando con pantalla..."
                "rerouting" -> "Recalculando nueva ruta..."
                "arrived" -> "¡Has llegado a tu destino!"
                else -> "Selecciona un destino para comenzar"
            }
        }

    val searchScopeText: String
        get() = when (searchLocationStatus) {
            SearchLocationStatus.AVAILABLE -> "Ordenado por cercanía a tu ubicación"
            SearchLocationStatus.PREPARING -> "Obteniendo ubicación GPS..."
            SearchLocationStatus.PERMISSION_DENIED -> "Sin permiso de ubicación"
            SearchLocationStatus.UNAVAILABLE -> "Ubicación GPS no disponible"
        }

    // ------------------------------------------------------------- gateway

    suspend fun saveGatewayAddress(address: String) {
        if (isNavigationActive || isUpdatingGateway) throw IllegalStateException("Finaliza la navegación antes de cambiar el gateway.")
        val url = GatewayConfiguration.normalizedUrl(address)
        isUpdatingGateway = true
        try {
            clearDestination()
            surroundingMap.changeGateway(url)
            gatewayClient = GatewayClient(url) { authToken }
            gatewayBaseUrl = url
            GatewayConfiguration.save(url, preferences)
            if (authToken != null) {
                refreshSessionAndFavorites()
            }
        } finally {
            isUpdatingGateway = false
        }
    }

    suspend fun checkGateway(address: String): String {
        val url = GatewayConfiguration.normalizedUrl(address)
        return try {
            val health = GatewayClient(url).health()
            if (health.status != "ok") throw IllegalStateException()
            if (health.readyForLiveNavigation) "Gateway conectado: navegación en tiempo real lista." else "Gateway conectado, pero la navegación en tiempo real no está activa."
        } catch (error: CancellationException) {
            throw error
        } catch (_: Exception) {
            "Error de conexión. Verifica la URL y que el gateway esté activo."
        }
    }

    fun gatewayClientOrNull(): GatewayClient? = gatewayClient
    fun currentBiasPoint(): WGS84Point? = searchLocation.latestPoint

    // ------------------------------------------------------------- destination search

    fun updateDestinationQuery(value: String) {
        if (isNavigationActive || isUpdatingGateway) return
        destinationQuery = value
        navigationFailure = null
        val query = value.trim()
        if (selectedPlace?.name == query) {
            placeSearchJob?.cancel()
            placeResults = emptyList()
            isSearchingPlaces = false
            return
        }
        if (selectedPlace?.name != query) {
            selectedPlace = null
            clearRoutePreviewState()
        }
        schedulePlaceSearch(query, delayMs = 480)
    }

    fun submitDestinationSearch() {
        if (isNavigationActive || isUpdatingGateway) return
        searchLocation.refresh()
        schedulePlaceSearch(destinationQuery.trim(), delayMs = 0)
    }

    fun selectPlace(place: PlaceSearchResult) {
        if (isUpdatingGateway) return
        placeSearchJob?.cancel()
        isSearchingPlaces = false
        placeSearchFailure = null
        navigationFailure = null
        selectedPlace = place
        destinationQuery = place.name
        placeResults = emptyList()
        remember(place)
        planRoutePreview()
    }

    fun clearDestination() {
        if (isNavigationActive) return
        placeSearchJob?.cancel()
        destinationQuery = ""
        selectedPlace = null
        placeResults = emptyList()
        isSearchingPlaces = false
        placeSearchFailure = null
        navigationFailure = null
        clearRoutePreviewState()
    }

    fun clearRecentPlaces() {
        recentPlaces = emptyList()
        preferences.remove(RECENT_PLACES_KEY)
    }

    private fun schedulePlaceSearch(query: String, delayMs: Long) {
        placeSearchJob?.cancel()
        placeSearchFailure = null
        val client = gatewayClient
        if (isUpdatingGateway || client == null || !isGatewayConfigured) {
            placeResults = emptyList()
            isSearchingPlaces = false
            if (query.length >= 2) placeSearchFailure = "Configura la dirección del gateway en Ajustes"
            return
        }
        if (query.length < 2 || selectedPlace?.name == query) {
            placeResults = emptyList()
            isSearchingPlaces = false
            return
        }
        // Never leave a previous query tappable while the next is in flight;
        // selecting a stale row could start navigation to the wrong POI.
        placeResults = emptyList()
        isSearchingPlaces = true
        placeSearchJob = scope.launch {
            try {
                if (delayMs > 0) delay(delayMs)
                val places = client.searchPlaces(query, searchLocation.latestPoint)
                if (destinationQuery.trim() != query) return@launch
                placeResults = deduplicated(places)
                isSearchingPlaces = false
                placeSearchFailure = if (placeResults.isEmpty()) "No se encontraron resultados para esta búsqueda" else null
            } catch (error: CancellationException) {
                throw error
            } catch (_: Exception) {
                placeResults = emptyList()
                isSearchingPlaces = false
                placeSearchFailure = "Error al buscar lugares; verifica tu conexión"
            }
        }
    }

    // ------------------------------------------------------------- route preview

    fun selectRoutePreview(id: String) {
        if (routePreviewCandidates.none { it.id == id }) return
        selectedRoutePreviewId = id
        navigationFailure = null
    }

    fun planRoutePreview() {
        if (isNavigationActive || isUpdatingGateway || selectedPlace == null) return
        if (!isGatewayConfigured) {
            failRoutePreview("Configura la dirección del gateway en Ajustes")
            return
        }
        routePreviewGeneration += 1
        routePreviewJob?.cancel()
        routePreviewJob = null
        routePreviewCandidates = emptyList()
        selectedRoutePreviewId = null
        routePreviewOrigin = null
        routePreviewFailure = null
        navigationFailure = null
        isPlanningRoutePreview = true

        if (searchLocationStatus == SearchLocationStatus.PERMISSION_DENIED) {
            failRoutePreview("Se requiere permiso de ubicación para calcular la ruta")
            return
        }
        // Always wait for a new fix: reusing the search-bias location can build
        // a route from home after the rider has already moved elsewhere.
        if (searchLocation.refreshForRoutePlanning()) return
        beginRoutePreviewRequestIfPossible()
    }

    private fun beginRoutePreviewRequestIfPossible() {
        val place = selectedPlace ?: return
        val origin = searchLocation.latestPoint ?: return
        val client = gatewayClient ?: return
        if (routePreviewJob != null || !isPlanningRoutePreview) return
        val placeIdentity = placeIdentity(place)
        routePreviewRequestId = (routePreviewRequestId + 1) and 0xFFFF_FFFFL
        if (routePreviewRequestId == 0L) routePreviewRequestId = 1
        val request = RouteRequest(
            requestId = routePreviewRequestId,
            origin = origin,
            destination = place.location,
            destinationPoiId = place.id.ifEmpty { null },
        )
        val generation = routePreviewGeneration
        routePreviewJob = scope.launch {
            try {
                val routes = client.routeOptions(request)
                val current = selectedPlace
                if (current == null || placeIdentity(current) != placeIdentity) return@launch
                val candidates = routes.mapIndexed { index, route -> RoutePreviewCandidate(index, route) }
                val first = candidates.firstOrNull()
                if (first == null) {
                    failRoutePreview("No se encontraron rutas disponibles")
                    return@launch
                }
                routePreviewCandidates = candidates
                selectedRoutePreviewId = first.id
                routePreviewOrigin = origin
                routePreviewFailure = null
                isPlanningRoutePreview = false
            } catch (error: CancellationException) {
                throw error
            } catch (_: Exception) {
                failRoutePreview("Error al calcular la ruta; verifica tu conexión")
            } finally {
                if (routePreviewGeneration == generation) routePreviewJob = null
            }
        }
    }

    private fun failRoutePreview(message: String) {
        routePreviewJob?.cancel()
        routePreviewJob = null
        routePreviewCandidates = emptyList()
        selectedRoutePreviewId = null
        routePreviewOrigin = null
        isPlanningRoutePreview = false
        routePreviewFailure = message
    }

    private fun clearRoutePreviewState() {
        routePreviewGeneration += 1
        routePreviewJob?.cancel()
        routePreviewJob = null
        routePreviewCandidates = emptyList()
        selectedRoutePreviewId = null
        routePreviewOrigin = null
        isPlanningRoutePreview = false
        routePreviewFailure = null
    }

    // ------------------------------------------------------------- navigation

    fun toggleNavigation() {
        when {
            isNavigationActive -> stopNavigation()
            selectedRoutePreview == null -> planRoutePreview()
            else -> startNavigation()
        }
    }

    fun startNavigation() {
        val client = gatewayClient
        if (isUpdatingGateway || client == null || !isGatewayConfigured) {
            navigationFailure = "Configura la dirección del gateway en Ajustes"
            return
        }
        val place = selectedPlace ?: run {
            navigationFailure = "Selecciona un destino antes de iniciar"
            return
        }
        val preview = selectedRoutePreview ?: run {
            navigationFailure = "Selecciona una de las rutas disponibles"
            return
        }
        val origin = routePreviewOrigin ?: run {
            navigationFailure = "La ubicación GPS cambió; recalculando ruta..."
            planRoutePreview()
            return
        }
        routePreviewJob?.cancel()
        routePreviewJob = null
        surroundingMap.reset()
        closeRuntime()
        val runtime = SharedNavigationRuntime(
            scope = scope,
            locationSource = liveLocation,
            routeProvider = PreviewSelectedRouteProvider(preview.route, origin, GatewayRouteProvider(client)),
        )
        bind(runtime)
        runtime.onTripCompleted = { payload ->
            scope.launch {
                runCatching { client.recordTrip(payload) }
            }
        }
        this.runtime = runtime
        isDemoActive = false
        navigationFailure = null
        val started = runtime.start(place.location, place.id.ifEmpty { null }, place.name)
        isNavigationActive = started
        if (started) {
            NavigationForegroundService.start(context)
        } else {
            closeRuntime()
        }
    }

    fun startDemoNavigation() {
        if (isNavigationActive || isUpdatingGateway) return
        surroundingMap.reset()
        closeRuntime()
        val session = DemoNavigationSession(demoFixture)
        val runtime = SharedNavigationRuntime(
            scope = scope,
            locationSource = DemoNavigationLocationSource(scope, session, demoFixture),
            routeProvider = DemoNavigationRouteProvider(gatewayClient?.let(::GatewayRouteProvider), session, demoFixture),
        )
        bind(runtime)
        this.runtime = runtime
        navigationFailure = null
        isDemoActive = true
        val started = runtime.start(demoFixture.requestedDestinationWgs84, demoFixture.destinationPoiId)
        isNavigationActive = started
        if (started) {
            NavigationForegroundService.start(context)
        } else {
            isDemoActive = false
            closeRuntime()
        }
    }

    fun stopNavigation() {
        closeRuntime()
        isNavigationActive = false
        isDemoActive = false
        navigationFailure = null
        surroundingMap.reset()
        NavigationForegroundService.stop(context)
        // Ending navigation returns to destination search, like the web shell.
        clearDestination()
    }

    fun toggleDeviceConnection() = bluetooth.toggleConnection()

    fun forgetDevice() {
        bluetooth.disconnect()
        bluetooth.forgetKnownDevice()
        bluetooth.connect()
    }

    private fun closeRuntime() {
        runtime?.close()
        runtime = null
    }

    private fun bind(runtime: SharedNavigationRuntime) {
        runtime.onSnapshot = { snapshot ->
            if (this.runtime === runtime || this.runtime == null) {
                navigation = snapshot
                if (snapshot.stateName == "navigating" || snapshot.stateName == "arrived") navigationFailure = null
                bluetooth.sendNavigationSnapshot(snapshot)
                if (snapshot.hasRouteView) {
                    surroundingMap.update(snapshot.routeViewOriginLatitudeDeg, snapshot.routeViewOriginLongitudeDeg)
                }
            }
        }
        runtime.onFailure = { message -> if (this.runtime === runtime) navigationFailure = message }
    }

    // ------------------------------------------------------------- recent places & favorites

    fun beginGoogleLogin(): String? {
        val baseUrl = gatewayBaseUrl
        if (baseUrl.isNullOrBlank() || !isGatewayConfigured) {
            authFailure = "Configura primero la dirección del gateway en Ajustes."
            return null
        }
        val verifier = AuthFlow.generateCodeVerifier()
        val challenge = AuthFlow.codeChallengeS256(verifier)
        preferences.putString(PENDING_OAUTH_VERIFIER_KEY, verifier)
        authFailure = null
        isAuthenticating = true
        return AuthFlow.buildGoogleStartUrl(baseUrl, challenge)
    }

    fun dismissAuthenticatingIfPending() {
        if (isAuthenticating) {
            isAuthenticating = false
        }
    }

    fun clearAuthFailure() {
        authFailure = null
    }

    fun handleAuthCallbackUri(uriString: String?) {
        when (val parsed = AuthFlow.parseCallbackUri(uriString)) {
            AuthCallbackResult.Ignored -> Unit
            is AuthCallbackResult.Failure -> {
                preferences.remove(PENDING_OAUTH_VERIFIER_KEY)
                isAuthenticating = false
                authFailure = AuthFlow.localizedErrorMessage(parsed.errorCode)
            }
            is AuthCallbackResult.Ticket -> {
                val client = gatewayClient
                val verifier = preferences.getString(PENDING_OAUTH_VERIFIER_KEY)
                preferences.remove(PENDING_OAUTH_VERIFIER_KEY)
                if (client == null || verifier.isNullOrBlank()) {
                    isAuthenticating = false
                    authFailure = "La solicitud de inicio de sesión expiró. Inténtalo de nuevo."
                    return
                }
                isAuthenticating = true
                authFailure = null
                scope.launch {
                    try {
                        val session = client.exchangeAuthTicket(parsed.ticket, verifier)
                        saveAuthSession(session.accessToken, session.user)
                        isAuthenticating = false
                        refreshFavorites()
                    } catch (error: CancellationException) {
                        throw error
                    } catch (error: Exception) {
                        isAuthenticating = false
                        authFailure = error.message ?: "No se pudo completar el inicio de sesión con Google."
                    }
                }
            }
        }
    }

    fun refreshSessionAndFavorites() {
        val client = gatewayClient ?: return
        if (authToken == null) return
        scope.launch {
            try {
                val me = client.fetchMe()
                val tokenToUse = me.refreshedToken ?: authToken ?: return@launch
                saveAuthSession(tokenToUse, me.user)
                refreshFavorites()
            } catch (error: CancellationException) {
                throw error
            } catch (_: GatewayException.Unauthorized) {
                signOut(expired = true)
            } catch (_: Exception) {
                // Keep cached session & favorites offline when server is temporarily unreachable.
            }
        }
    }

    fun refreshFavorites() {
        val client = gatewayClient ?: return
        if (authToken == null) return
        isLoadingFavorites = true
        favoritesFailure = null
        scope.launch {
            try {
                val list = client.listFavorites()
                favoriteAddresses = list
                cacheFavorites(list)
                favoritesFailure = null
            } catch (error: CancellationException) {
                throw error
            } catch (_: GatewayException.Unauthorized) {
                signOut(expired = true)
            } catch (_: Exception) {
                favoritesFailure = "No se pudieron sincronizar tus favoritas; mostrando caché local."
            } finally {
                isLoadingFavorites = false
            }
        }
    }

    fun favoriteMatching(place: PlaceSearchResult): FavoriteAddress? {
        if (place.id.isNotEmpty()) {
            favoriteAddresses.firstOrNull { it.placeId == place.id }?.let { return it }
        }
        return favoriteAddresses.firstOrNull {
            PreviewSelectedRouteProvider.distanceM(it.location, place.location) <= 25.0
        }
    }

    fun selectFavorite(favorite: FavoriteAddress) {
        selectPlace(favorite.toPlaceSearchResult())
    }

    suspend fun saveFavorite(place: PlaceSearchResult, label: String, icon: String): FavoriteAddress {
        val client = gatewayClient ?: throw IllegalStateException("Configura la dirección del gateway en Ajustes.")
        if (!isSignedIn) throw IllegalStateException("Inicia sesión con Google para guardar favoritas.")
        val cleanLabel = label.trim().ifEmpty { place.name }
        val existing = favoriteMatching(place)
        val saved = try {
            if (existing != null) {
                client.updateFavorite(existing.id, UpdateFavoriteRequest(label = cleanLabel, icon = icon))
            } else {
                client.createFavorite(
                    CreateFavoriteRequest(
                        label = cleanLabel,
                        icon = icon,
                        placeId = place.id.ifEmpty { null },
                        placeName = place.name,
                        address = place.address.ifEmpty { null },
                        city = place.city.ifEmpty { null },
                        district = place.district.ifEmpty { null },
                        displayArea = place.displayArea.ifEmpty { null },
                        location = place.location,
                    ),
                )
            }
        } catch (unauth: GatewayException.Unauthorized) {
            signOut(expired = true)
            throw unauth
        }
        val updated = (listOf(saved) + favoriteAddresses.filter { it.id != saved.id })
            .sortedWith(compareBy<FavoriteAddress> { it.sortOrder }.thenByDescending { it.updatedAtMs })
        favoriteAddresses = updated
        cacheFavorites(updated)
        return saved
    }

    suspend fun updateFavorite(id: String, label: String, icon: String): FavoriteAddress {
        val client = gatewayClient ?: throw IllegalStateException("Configura la dirección del gateway en Ajustes.")
        val cleanLabel = label.trim()
        require(cleanLabel.isNotEmpty()) { "Escribe un nombre para tu dirección favorita." }
        val updatedItem = try {
            client.updateFavorite(id, UpdateFavoriteRequest(label = cleanLabel, icon = icon))
        } catch (unauth: GatewayException.Unauthorized) {
            signOut(expired = true)
            throw unauth
        }
        val updated = favoriteAddresses.map { if (it.id == id) updatedItem else it }
            .sortedWith(compareBy<FavoriteAddress> { it.sortOrder }.thenByDescending { it.updatedAtMs })
        favoriteAddresses = updated
        cacheFavorites(updated)
        return updatedItem
    }

    suspend fun deleteFavorite(id: String) {
        val client = gatewayClient ?: throw IllegalStateException("Configura la dirección del gateway en Ajustes.")
        try {
            client.deleteFavorite(id)
        } catch (unauth: GatewayException.Unauthorized) {
            signOut(expired = true)
            throw unauth
        }
        val updated = favoriteAddresses.filterNot { it.id == id }
        favoriteAddresses = updated
        cacheFavorites(updated)
    }

    fun signOut(expired: Boolean = false) {
        authToken = null
        currentUser = null
        favoriteAddresses = emptyList()
        favoritesFailure = null
        isAuthenticating = false
        authFailure = if (expired) "Tu sesión expiró. Vuelve a iniciar sesión con Google." else null
        preferences.remove(AUTH_TOKEN_KEY)
        preferences.remove(AUTH_USER_KEY)
        preferences.remove(FAVORITES_CACHE_KEY)
        preferences.remove(PENDING_OAUTH_VERIFIER_KEY)
    }

    private fun saveAuthSession(token: String, user: UserProfile) {
        authToken = token
        currentUser = user
        authFailure = null
        preferences.putString(AUTH_TOKEN_KEY, token)
        preferences.putString(AUTH_USER_KEY, gatewayJson.encodeToString(UserProfile.serializer(), user))
    }

    private fun cacheFavorites(list: List<FavoriteAddress>) {
        preferences.putString(
            FAVORITES_CACHE_KEY,
            gatewayJson.encodeToString(ListSerializer(FavoriteAddress.serializer()), list),
        )
    }

    private fun loadSavedAuthAndFavorites() {
        val savedToken = preferences.getString(AUTH_TOKEN_KEY)?.takeIf { it.isNotBlank() }
        val savedUser = runCatching {
            preferences.getString(AUTH_USER_KEY)?.let {
                gatewayJson.decodeFromString(UserProfile.serializer(), it)
            }
        }.getOrNull()
        if (savedToken != null && savedUser != null) {
            authToken = savedToken
            currentUser = savedUser
            favoriteAddresses = runCatching {
                val raw = preferences.getString(FAVORITES_CACHE_KEY) ?: return@runCatching emptyList()
                gatewayJson.decodeFromString(ListSerializer(FavoriteAddress.serializer()), raw)
            }.getOrDefault(emptyList())
        }
    }

    private fun remember(place: PlaceSearchResult) {
        val key = placeIdentity(place)
        // Distance belongs to one fix, not to the place itself.
        val updated = listOf(place.copy(distanceM = null)) + recentPlaces.filter { placeIdentity(it) != key }
        recentPlaces = updated.take(8)
        preferences.putString(RECENT_PLACES_KEY, gatewayJson.encodeToString(ListSerializer(PlaceSearchResult.serializer()), recentPlaces))
    }

    private fun loadRecentPlaces(): List<PlaceSearchResult> = runCatching {
        val raw = preferences.getString(RECENT_PLACES_KEY) ?: return emptyList()
        deduplicated(gatewayJson.decodeFromString(ListSerializer(PlaceSearchResult.serializer()), raw)).take(8)
    }.getOrDefault(emptyList())

    companion object {
        private const val RECENT_PLACES_KEY = "MotoGPS.RecentPlaces.v1"
        private const val AUTH_TOKEN_KEY = "MotoGPS.AuthToken.v1"
        private const val AUTH_USER_KEY = "MotoGPS.AuthUser.v1"
        private const val FAVORITES_CACHE_KEY = "MotoGPS.FavoritesCache.v1"
        private const val PENDING_OAUTH_VERIFIER_KEY = "MotoGPS.PendingOAuthVerifier.v1"

        fun deduplicated(places: List<PlaceSearchResult>): List<PlaceSearchResult> {
            val seen = HashSet<String>()
            return places.filter { seen.add(placeIdentity(it)) }
        }

        fun placeIdentity(place: PlaceSearchResult): String =
            if (place.id.isNotEmpty()) "id:${place.id}" else "geo:${place.name}|${place.location.longitudeDeg}|${place.location.latitudeDeg}"
    }
}
