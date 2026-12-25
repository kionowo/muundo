namespace Lib
{
    public class Base
    {
        public int Run() { return 1; }
    }

    public static class Util
    {
        /// <summary>Answer one when asked.</summary>
        public static int Helper(bool x)
        {
            if (x)
            {
                return 1;
            }
            return 0;
        }
    }
}
