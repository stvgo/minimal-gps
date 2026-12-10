package top.maler.motogps.ui

import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Build
import androidx.compose.material.icons.filled.Favorite
import androidx.compose.material.icons.filled.Home
import androidx.compose.material.icons.filled.Place
import androidx.compose.material.icons.filled.Search
import androidx.compose.material.icons.filled.Star
import androidx.compose.material.icons.filled.Work
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import top.maler.motogps.app.AppModel
import top.maler.motogps.model.FavoriteAddress
import top.maler.motogps.model.PlaceSearchResult

data class FavoritePreset(val icon: String, val label: String)

val favoritePresets = listOf(
    FavoritePreset("home", "Casa"),
    FavoritePreset("work", "Trabajo"),
    FavoritePreset("wrench", "Taller"),
    FavoritePreset("heart", "Favorito"),
    FavoritePreset("star", "Otro"),
)

fun favoriteIcon(icon: String): ImageVector = when (icon) {
    "home" -> Icons.Default.Home
    "work" -> Icons.Default.Work
    "wrench" -> Icons.Default.Build
    "heart" -> Icons.Default.Favorite
    "pin" -> Icons.Default.Place
    else -> Icons.Default.Star
}

@Composable
fun favoriteIconTint(icon: String): Color = when (icon) {
    "home" -> MotoColors.Blue
    "work" -> MotoColors.Green
    "wrench" -> MotoColors.Orange
    "heart" -> MotoColors.Red
    else -> Color(0xFFFFB300)
}

@Composable
fun SaveFavoriteDialog(
    model: AppModel,
    place: PlaceSearchResult?,
    existing: FavoriteAddress?,
    onDismiss: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    var label by remember(existing, place) {
        mutableStateOf(existing?.label ?: place?.name.orEmpty())
    }
    var icon by remember(existing) {
        mutableStateOf(existing?.icon ?: "star")
    }
    var saving by remember { mutableStateOf(false) }
    var errorMessage by remember { mutableStateOf<String?>(null) }

    val placeSummary = existing?.placeName ?: place?.name.orEmpty()

    AlertDialog(
        onDismissRequest = { if (!saving) onDismiss() },
        title = {
            Text(if (existing == null) "Guardar favorita" else "Editar favorita")
        },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                if (placeSummary.isNotEmpty()) {
                    Text(
                        placeSummary,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                Row(
                    modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    favoritePresets.forEach { preset ->
                        FilterChip(
                            selected = icon == preset.icon,
                            onClick = {
                                icon = preset.icon
                                if (preset.icon != "star" &&
                                    (label.isBlank() || label == placeSummary || favoritePresets.any { it.label == label })
                                ) {
                                    label = preset.label
                                }
                            },
                            label = { Text(preset.label) },
                            leadingIcon = {
                                Icon(
                                    favoriteIcon(preset.icon),
                                    contentDescription = null,
                                    modifier = Modifier.size(16.dp),
                                )
                            },
                        )
                    }
                }
                OutlinedTextField(
                    value = label,
                    onValueChange = {
                        label = it
                        errorMessage = null
                    },
                    label = { Text("Nombre (ej: Casa, Trabajo)") },
                    singleLine = true,
                    enabled = !saving,
                    shape = RoundedCornerShape(12.dp),
                    modifier = Modifier.fillMaxWidth(),
                )
                errorMessage?.let { msg ->
                    Text(msg, style = MaterialTheme.typography.bodySmall, color = MotoColors.Red)
                }
            }
        },
        confirmButton = {
            Button(
                enabled = !saving && label.trim().isNotEmpty(),
                onClick = {
                    saving = true
                    errorMessage = null
                    scope.launch {
                        try {
                            if (existing != null) {
                                model.updateFavorite(existing.id, label, icon)
                            } else if (place != null) {
                                model.saveFavorite(place, label, icon)
                            }
                            onDismiss()
                        } catch (error: CancellationException) {
                            throw error
                        } catch (error: Exception) {
                            errorMessage = error.message ?: "No se pudo guardar."
                            saving = false
                        }
                    }
                },
            ) {
                if (saving) {
                    CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp, color = Color.White)
                    Spacer(Modifier.width(8.dp))
                }
                Text("Guardar")
            }
        },
        dismissButton = {
            Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                if (existing != null) {
                    TextButton(
                        enabled = !saving,
                        onClick = {
                            saving = true
                            errorMessage = null
                            scope.launch {
                                try {
                                    model.deleteFavorite(existing.id)
                                    onDismiss()
                                } catch (error: CancellationException) {
                                    throw error
                                } catch (error: Exception) {
                                    errorMessage = error.message ?: "No se pudo eliminar."
                                    saving = false
                                }
                            }
                        },
                    ) {
                        Text("Eliminar", color = MotoColors.Red)
                    }
                }
                TextButton(enabled = !saving, onClick = onDismiss) {
                    Text("Cancelar")
                }
            }
        },
    )
}

@Composable
fun AddFavoritePickerDialog(
    model: AppModel,
    onDismiss: () -> Unit,
    onPlacePicked: (PlaceSearchResult) -> Unit,
) {
    var query by remember { mutableStateOf("") }
    var searching by remember { mutableStateOf(false) }
    var results by remember { mutableStateOf<List<PlaceSearchResult>>(emptyList()) }
    var searchError by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(query) {
        val trimmed = query.trim()
        searchError = null
        if (trimmed.length < 2) {
            results = emptyList()
            searching = false
            return@LaunchedEffect
        }
        val client = model.gatewayClientOrNull()
        if (client == null || !model.isGatewayConfigured) {
            results = emptyList()
            searching = false
            searchError = "Configura el gateway primero."
            return@LaunchedEffect
        }
        searching = true
        delay(400)
        try {
            val found = client.searchPlaces(trimmed, model.currentBiasPoint())
            results = AppModel.deduplicated(found)
            if (results.isEmpty()) searchError = "No se encontraron lugares."
        } catch (error: CancellationException) {
            throw error
        } catch (_: Exception) {
            results = emptyList()
            searchError = "Error al buscar direcciones."
        } finally {
            searching = false
        }
    }

    val shownPlaces = if (query.trim().length >= 2) results else model.recentPlaces

    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Agregar dirección favorita") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                OutlinedTextField(
                    value = query,
                    onValueChange = { query = it },
                    placeholder = { Text("Buscar lugar o dirección") },
                    leadingIcon = { Icon(Icons.Default.Search, contentDescription = null) },
                    singleLine = true,
                    shape = RoundedCornerShape(12.dp),
                    modifier = Modifier.fillMaxWidth(),
                )
                when {
                    searching -> Row(
                        Modifier.fillMaxWidth().padding(vertical = 12.dp),
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                        Text("Buscando...", style = MaterialTheme.typography.bodyMedium)
                    }

                    searchError != null -> Text(
                        searchError.orEmpty(),
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )

                    shownPlaces.isEmpty() -> Text(
                        "Escribe el nombre de una dirección o negocio para guardarlo.",
                        style = MaterialTheme.typography.bodyMedium,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )

                    else -> {
                        if (query.trim().length < 2) {
                            Text(
                                "Recientes",
                                style = MaterialTheme.typography.labelMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                        LazyColumn(Modifier.fillMaxWidth().heightIn(max = 260.dp)) {
                            itemsIndexed(shownPlaces) { idx, place ->
                                if (idx > 0) HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                                Column(
                                    Modifier
                                        .fillMaxWidth()
                                        .clickable { onPlacePicked(place) }
                                        .padding(vertical = 10.dp),
                                ) {
                                    Text(place.name, fontWeight = FontWeight.Medium, maxLines = 1, overflow = TextOverflow.Ellipsis)
                                    Text(
                                        placeSubtitle(place),
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        maxLines = 2,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                            }
                        }
                    }
                }
            }
        },
        confirmButton = {},
        dismissButton = {
            TextButton(onClick = onDismiss) { Text("Cerrar") }
        },
    )
}

@Composable
fun SignInRequiredForFavoritesDialog(
    isAuthenticating: Boolean,
    onSignIn: () -> Unit,
    onDismiss: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text("Guarda tus favoritas") },
        text = {
            Text(
                "Inicia sesión con Google para guardar direcciones favoritas en tu cuenta y conservarlas aunque reinstales la app.",
                style = MaterialTheme.typography.bodyMedium,
            )
        },
        confirmButton = {
            Button(enabled = !isAuthenticating, onClick = onSignIn) {
                Text(if (isAuthenticating) "Abriendo Google..." else "Continuar con Google")
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text("Ahora no") }
        },
    )
}
