# The engine bridge's external functions are looked up by name from
# libhatchzip_android.so, so the class and its methods keep their names.
-keep class dev.hatchzip.app.engine.Native {
    native <methods>;
}
