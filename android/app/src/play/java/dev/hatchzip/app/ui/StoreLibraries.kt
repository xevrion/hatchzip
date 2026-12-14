package dev.hatchzip.app.ui

/**
 * The libraries only the Play build ships: Play Billing and what it brings
 * in, by Maven group, with the licence each group's POMs name.
 */
val STORE_LIBRARIES = listOf(
    Notice("androidx.fragment", "Apache-2.0"),
    Notice("androidx.viewpager", "Apache-2.0"),
    Notice("com.android.billingclient", "Android Software Development Kit License"),
    Notice("com.google.android.datatransport", "Apache-2.0"),
    Notice("com.google.android.gms", "Android Software Development Kit License"),
    Notice("com.google.firebase", "Apache-2.0"),
    Notice("javax.inject", "Apache-2.0"),
)
