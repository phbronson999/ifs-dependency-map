-----------------------------------------------------------------------------
--  Logical unit: AppTrace
--  Component:    FNDBAS
-----------------------------------------------------------------------------
layer Core;

-- The package is App_Trace_SYS (DB_PACKAGE_NAME in AppTrace.utility), not App_Trace_API.
PROCEDURE Log_Text (
   text_ IN VARCHAR2 )
IS
BEGIN
   NULL;
END Log_Text;
