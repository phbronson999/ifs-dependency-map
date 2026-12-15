-----------------------------------------------------------------------------
--  Logical unit: ShopOrderUtil
--  Component:    SHPORD
-----------------------------------------------------------------------------
layer Core;

-------------------- PUBLIC DECLARATIONS ------------------------------------

  -- Indented, but still package level.
  Max_Lines CONSTANT NUMBER := 100;

TYPE Line_Count_Tab IS TABLE OF NUMBER INDEX BY BINARY_INTEGER;

-------------------- LU SPECIFIC PUBLIC METHODS -----------------------------

FUNCTION Get_Receipt_Count (
   order_no_ IN VARCHAR2 ) RETURN NUMBER
IS
   -- Local to the method, so not something Shop_Order_Util_API.Local_Count can name.
   local_count NUMBER := 0;
BEGIN
   RETURN local_count;
END Get_Receipt_Count;
