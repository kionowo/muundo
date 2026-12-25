<?php

namespace App;

use Lib\Base;
use Lib\Util;

class Sub extends Base
{
    public static function main(array $args): void
    {
        Util::helper(true);
    }
}
