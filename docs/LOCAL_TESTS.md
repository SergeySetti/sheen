# sheen: some local fake data tests

Do this and test this case yourself against the most of the sheen functionality. Close to human manual testing. Fix errors found. Don't commit the data

1. Create a 10Gb CSV. Add a banner with sobe garbage 
2. Add non-row strings in 5 random places
3. Encoding  Windows-1251
4. Non ACII characters in header and data
5. Null bytes in the middle of some rows
6. Non standard delimiter (pipe `|` instead of comma)
7. Introduce non-matched to columns counts in some rows (extra columns, missing columns)
8. Add a few rows with a `|` inside the free text (so they parse as 4 columns instead of 3)
9. Add empty lines in random places
10. Add a few rows with a `"` or `'` inside the free text (so they parse as 4 columns instead of 3)
11. .txt as extension instead of .csv
