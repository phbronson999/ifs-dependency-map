-----------------------------------------------------------------------------
--  Logical unit: ShopOrderNote
--  Component:    SHPORD
-----------------------------------------------------------------------------
layer Core;

-- The file is named after the package (DB_PACKAGE_NAME SHOP_ORD_NOTE_API), not the LU.
PROCEDURE Clear_Note (
   note_id_ IN NUMBER )
IS
BEGIN
   NULL;
END Clear_Note;
