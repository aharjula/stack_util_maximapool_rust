<?php
// SPDX-License-Identifier: GPL-3.0-or-later
// Generates maximalocal.mac with one STACK version's own PHP code.
// Usage: php harness.php DIR (DIR holds installhelper.class.php and, if any,
// casstring.units.class.php of that version).
error_reporting(E_ERROR | E_PARSE);
define('MOODLE_INTERNAL', true);
$dir = $argv[1];
$CFG = new stdClass();
$CFG->dirroot = '/MOODLE';
$CFG->dataroot = '/DATA';
function get_config($plugin, $name = null) {
    $s = new stdClass();
    $s->platform = 'server';
    $s->maximaversion = '5.47.0';
    $s->plotcommand = '';
    $s->maximalibraries = 'stats, distrib, descriptive, simplex';
    $s->castimeout = 10;
    $s->maximacommand = '';
    $s->maximacommandopt = '';
    $s->maximacommandserver = '';
    $s->serveruserpass = '';
    $s->casresultscache = 'db';
    $s->casdebugging = 0;
    $s->mathsdisplay = 'mathjax';
    $s->replacedollars = 0;
    $s->stackmaximaversion = '';
    $s->lisp = '';
    return $name === null ? $s : ($s->$name ?? null);
}
function get_string($a, $b = '', $c = null) { return $a; }
function stack_string($a, $b = null) { return $a; }
function make_writable_directory($d) {}
class stack_utils {
    public static function convert_slash_paths($p) { return str_replace('\\', '/', $p); }
}
class stack_maxima_latex_tidy {}
if (file_exists("$dir/casstring.units.class.php")) {
    require("$dir/casstring.units.class.php");
}
require("$dir/installhelper.class.php");
$c = new stack_cas_configuration();
echo $c->get_maximalocal_contents();
