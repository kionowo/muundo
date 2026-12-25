<?php

namespace Lib;

class Base
{
    public function run(): int
    {
        return 1;
    }
}

class Util
{
    /** Answer one when asked. */
    public static function helper(bool $x): int
    {
        if ($x) {
            return 1;
        }
        return 0;
    }
}
