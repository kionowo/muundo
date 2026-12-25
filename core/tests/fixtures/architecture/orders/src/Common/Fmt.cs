namespace Shop.Common
{
    /// Formatting shared by every part of the shop.
    public static class Fmt
    {
        public static string Money(long cents) => (cents / 100.0).ToString();
    }
}
