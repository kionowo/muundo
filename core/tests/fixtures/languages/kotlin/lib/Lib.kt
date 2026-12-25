package lib

open class Base {
    fun run(): Int = 1
}

/** Answer one when asked. */
fun helper(x: Boolean): Int {
    if (x) {
        return 1
    }
    return 0
}
